//! Holds `getHeader` until shortly before the client's deadline, so the proposer gets the best
//! bid of the slot instead of the one available when its request arrived.

use std::{sync::Arc, time::Duration};

use axum::http::HeaderMap;
use helix_types::SignedValidatorRegistration;
use http::header::USER_AGENT;
use serde::{Deserialize, Serialize};

use crate::{
    PreferencesHeader, ValidatorPreferences,
    api::{HEADER_START_TIME_UNIX_MS, HEADER_TIMEOUT_MS, proposer_api::GetHeaderParams},
    api_provider::{ApiProvider, DefaultApiProvider, TimingResult, header_u64},
    utils::utcnow_ms,
};

/// Older mev-boost releases stamp the send time here instead of `Date-Milliseconds`.
const HEADER_MEV_BOOST_START_TIME_UNIX_MS: &str = "x-mevboost-starttimeunixms";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TimingGameConfig {
    /// Hold for a client that sends no `X-Timeout-Ms`, unless its preferences set `delay_ms`.
    pub max_header_delay_ms: u64,
    /// No hold ends later than this many ms into the slot, whatever the client asks for.
    pub latest_header_delay_ms_in_slot: u64,
    /// One-way latency assumed for a client that sends no start time.
    pub default_client_latency_ms: u64,
    /// Kept back from the deadline for fetching, signing and encoding the bid.
    pub reply_margin_ms: u64,
}

impl Default for TimingGameConfig {
    fn default() -> Self {
        Self {
            max_header_delay_ms: 650,
            latest_header_delay_ms_in_slot: 2000,
            default_client_latency_ms: 150,
            reply_margin_ms: 5,
        }
    }
}

impl TimingGameConfig {
    /// How long to hold a request that arrived `ms_into_slot` into the slot, or `None` to answer
    /// at once. `client_sent_ms` and `timeout_ms` are the client's start time and timeout headers.
    ///
    /// The reply has to reach the client by `client_sent_ms + timeout_ms`, and it travels back
    /// about as long as the request took to arrive, so the round trip is taken off the timeout.
    pub fn hold_ms(
        &self,
        client_sent_ms: Option<u64>,
        timeout_ms: Option<u64>,
        preferences: &ValidatorPreferences,
        ms_into_slot: u64,
        now_ms: u64,
    ) -> Option<u64> {
        let target_ms = match timeout_ms {
            Some(timeout_ms) => {
                let one_way_ms = client_sent_ms.map_or(self.default_client_latency_ms, |sent_ms| {
                    now_ms.saturating_sub(sent_ms) * 105 / 100
                });
                timeout_ms.saturating_sub(2 * one_way_ms)
            }
            None if preferences.header_delay => {
                preferences.delay_ms.unwrap_or(self.max_header_delay_ms)
            }
            None => return None,
        };
        let slot_limit_ms = self.latest_header_delay_ms_in_slot.saturating_sub(ms_into_slot);
        let hold_ms = target_ms.min(slot_limit_ms).saturating_sub(self.reply_margin_ms);
        (hold_ms > 0).then_some(hold_ms)
    }
}

#[derive(Clone)]
pub struct TimingGamesApiProvider {
    config: TimingGameConfig,
}

impl TimingGamesApiProvider {
    pub fn new(config: TimingGameConfig) -> Self {
        Self { config }
    }
}

impl ApiProvider for TimingGamesApiProvider {
    fn get_timing(
        &self,
        _params: &GetHeaderParams,
        headers: &HeaderMap,
        preferences: &ValidatorPreferences,
        ms_into_slot: u64,
    ) -> Result<TimingResult, &'static str> {
        let client_sent_ms = header_u64(headers, HEADER_START_TIME_UNIX_MS)
            .or_else(|| header_u64(headers, HEADER_MEV_BOOST_START_TIME_UNIX_MS));
        let timeout_ms = header_u64(headers, HEADER_TIMEOUT_MS);
        let hold_ms =
            self.config.hold_ms(client_sent_ms, timeout_ms, preferences, ms_into_slot, utcnow_ms());
        Ok(TimingResult {
            sleep_time: hold_ms.map(Duration::from_millis),
            is_mev_boost: client_sent_ms.is_some(),
            timeout_ms,
            timeout_source: timeout_ms.map_or("", |_| HEADER_TIMEOUT_MS),
        })
    }

    fn get_metadata(&self, headers: &HeaderMap) -> Option<String> {
        headers.get(USER_AGENT)?.to_str().ok().map(str::to_owned)
    }

    fn get_preferences(
        &self,
        headers: &HeaderMap,
        query_prefs: &PreferencesHeader,
        fallback: Arc<ValidatorPreferences>,
        registrations: &[SignedValidatorRegistration],
    ) -> ValidatorPreferences {
        DefaultApiProvider.get_preferences(headers, query_prefs, fallback, registrations)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW_MS: u64 = 1_000_000;

    fn timeout_only() -> ValidatorPreferences {
        ValidatorPreferences { header_delay: false, ..Default::default() }
    }

    /// Vouch: 2050 ms timeout stamped 100 ms into the slot, 20 ms away. The reply is sent at
    /// 2050 - 2 * 21 - 5 = 2003 ms after the request left, landing before the deadline.
    #[test]
    fn holds_until_the_client_deadline_less_the_round_trip() {
        let config =
            TimingGameConfig { latest_header_delay_ms_in_slot: 3000, ..Default::default() };
        let hold = config.hold_ms(Some(NOW_MS - 20), Some(2050), &timeout_only(), 120, NOW_MS);
        assert_eq!(hold, Some(2050 - 2 * 21 - 5));
    }

    /// A re-poll stating the same timeout later in the slot ends at the slot limit instead.
    #[test]
    fn a_late_request_is_held_only_up_to_the_slot_limit() {
        let config = TimingGameConfig::default();
        let hold = config.hold_ms(Some(NOW_MS - 20), Some(2050), &timeout_only(), 1000, NOW_MS);
        assert_eq!(hold, Some(2000 - 1000 - 5));
    }

    #[test]
    fn a_request_past_the_slot_limit_is_answered_at_once() {
        let config = TimingGameConfig::default();
        assert_eq!(config.hold_ms(Some(NOW_MS), Some(2050), &timeout_only(), 2100, NOW_MS), None);
    }

    #[test]
    fn without_a_start_time_the_default_latency_is_assumed() {
        let config =
            TimingGameConfig { latest_header_delay_ms_in_slot: 3000, ..Default::default() };
        let hold = config.hold_ms(None, Some(1000), &timeout_only(), 0, NOW_MS);
        assert_eq!(hold, Some(1000 - 2 * 150 - 5));
    }

    #[test]
    fn without_a_timeout_the_proposer_preferences_decide() {
        let config = TimingGameConfig::default();
        let delayed = ValidatorPreferences { delay_ms: Some(300), ..Default::default() };
        assert_eq!(config.hold_ms(None, None, &delayed, 100, NOW_MS), Some(295));
        assert_eq!(
            config.hold_ms(None, None, &ValidatorPreferences::default(), 100, NOW_MS),
            Some(645)
        );
        assert_eq!(config.hold_ms(None, None, &timeout_only(), 100, NOW_MS), None);
    }

    /// A start time ahead of our clock counts as zero latency, not as an underflow.
    #[test]
    fn a_client_clock_ahead_of_ours_counts_as_no_latency() {
        let config =
            TimingGameConfig { latest_header_delay_ms_in_slot: 3000, ..Default::default() };
        let hold = config.hold_ms(Some(NOW_MS + 50), Some(1000), &timeout_only(), 0, NOW_MS);
        assert_eq!(hold, Some(995));
    }
}

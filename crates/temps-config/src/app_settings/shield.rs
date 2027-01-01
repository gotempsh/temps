// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What Shield shares between environments, for the whole platform.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Platform-wide Shield settings (ADR 066, I10).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct ShieldSettings {
    /// Whether what one environment's visitors did counts for every
    /// environment (D9): addresses and fingerprints learned from events are
    /// proposed, and an approved proposal applies fleet-wide. Off, nothing
    /// is proposed or applied, automatic bans included.
    #[schema(required)]
    pub share_observations: bool,
    /// Banning attacking addresses without waiting for an approval.
    #[schema(required)]
    pub auto_ban: ShieldAutoBanSettings,
}

impl Default for ShieldSettings {
    fn default() -> Self {
        Self {
            share_observations: true,
            auto_ban: ShieldAutoBanSettings::default(),
        }
    }
}

/// When an address is banned without an approval, and for how long (ADR
/// 066, D9). Each ban in a row lasts `backoff_multiplier` times as long as
/// the one before it, up to `max_ban_minutes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct ShieldAutoBanSettings {
    /// Off by default: everything learned waits for an approval.
    #[schema(required)]
    pub enabled: bool,
    /// Probes for leaked secrets (`/.env`, `/.git`) from one address within
    /// an hour that ban it. One known exploit attempt is always enough.
    #[schema(required, minimum = 1, maximum = 1000)]
    pub probe_threshold: u32,
    /// How long an address's first ban lasts.
    #[schema(required, minimum = 5, maximum = 43200)]
    pub first_ban_minutes: u32,
    /// How many times longer each further ban is; 1 keeps them all equal.
    #[schema(required, minimum = 1, maximum = 100)]
    pub backoff_multiplier: u32,
    /// No ban lasts longer than this.
    #[schema(required, minimum = 5, maximum = 129600)]
    pub max_ban_minutes: u32,
    /// Days after its last ban ended that an address starts over at the
    /// first ban's length.
    #[schema(required, minimum = 1, maximum = 365)]
    pub forget_after_days: u32,
}

impl Default for ShieldAutoBanSettings {
    /// One hour, then a day, then a week.
    fn default() -> Self {
        Self {
            enabled: false,
            probe_threshold: 5,
            first_ban_minutes: 60,
            backoff_multiplier: 24,
            max_ban_minutes: 7 * 24 * 60,
            forget_after_days: 30,
        }
    }
}

impl ShieldAutoBanSettings {
    pub const PROBE_THRESHOLD: std::ops::RangeInclusive<u32> = 1..=1000;
    /// Below five minutes a ban is over before every ingress has it.
    pub const FIRST_BAN_MINUTES: std::ops::RangeInclusive<u32> = 5..=30 * 24 * 60;
    pub const BACKOFF_MULTIPLIER: std::ops::RangeInclusive<u32> = 1..=100;
    pub const MAX_BAN_MINUTES: std::ops::RangeInclusive<u32> = 5..=90 * 24 * 60;
    pub const FORGET_AFTER_DAYS: std::ops::RangeInclusive<u32> = 1..=365;

    /// How long the `offence`th ban in a row lasts, the first being 1.
    pub fn ban_minutes(&self, offence: u32) -> u32 {
        self.backoff_multiplier
            .saturating_pow(offence.saturating_sub(1))
            .saturating_mul(self.first_ban_minutes)
            .min(self.max_ban_minutes)
    }

    /// Why these settings cannot be saved, naming the field.
    pub fn validate(&self) -> Result<(), String> {
        for (field, value, allowed) in [
            (
                "probe_threshold",
                self.probe_threshold,
                Self::PROBE_THRESHOLD,
            ),
            (
                "first_ban_minutes",
                self.first_ban_minutes,
                Self::FIRST_BAN_MINUTES,
            ),
            (
                "backoff_multiplier",
                self.backoff_multiplier,
                Self::BACKOFF_MULTIPLIER,
            ),
            (
                "max_ban_minutes",
                self.max_ban_minutes,
                Self::MAX_BAN_MINUTES,
            ),
            (
                "forget_after_days",
                self.forget_after_days,
                Self::FORGET_AFTER_DAYS,
            ),
        ] {
            if !allowed.contains(&value) {
                return Err(format!(
                    "auto_ban.{field} is {value}; it must be between {} and {}",
                    allowed.start(),
                    allowed.end()
                ));
            }
        }
        if self.max_ban_minutes < self.first_ban_minutes {
            return Err(format!(
                "auto_ban.max_ban_minutes is {}, shorter than the first ban of {} minutes",
                self.max_ban_minutes, self.first_ban_minutes
            ));
        }
        Ok(())
    }
}

/// A change to [`ShieldSettings`]. What is left out keeps its value, so a
/// client that does not know a setting never resets it. A field this does
/// not have is refused: a misspelled `enabled` must not look saved.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateShieldSettingsRequest {
    /// Whether Shield learns from attacks across every environment.
    pub share_observations: Option<bool>,
    pub auto_ban: Option<UpdateShieldAutoBanRequest>,
}

/// A change to [`ShieldAutoBanSettings`]; what is left out keeps its value.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateShieldAutoBanRequest {
    /// Ban attacking addresses without waiting for an approval.
    pub enabled: Option<bool>,
    /// Secret probes from one address within an hour that ban it, 1 to 1000.
    #[schema(minimum = 1, maximum = 1000)]
    pub probe_threshold: Option<u32>,
    /// Length of the first ban in minutes, 5 to 43200.
    #[schema(minimum = 5, maximum = 43200)]
    pub first_ban_minutes: Option<u32>,
    /// How many times longer each further ban is, 1 to 100.
    #[schema(minimum = 1, maximum = 100)]
    pub backoff_multiplier: Option<u32>,
    /// Longest a ban may last in minutes, 5 to 129600.
    #[schema(minimum = 5, maximum = 129600)]
    pub max_ban_minutes: Option<u32>,
    /// Days without a ban after which an address starts over, 1 to 365.
    #[schema(minimum = 1, maximum = 365)]
    pub forget_after_days: Option<u32>,
}

impl UpdateShieldSettingsRequest {
    /// `current` with this change, or why the result cannot be saved.
    pub fn apply(&self, current: &ShieldSettings) -> Result<ShieldSettings, String> {
        let mut changed = current.clone();
        if let Some(share_observations) = self.share_observations {
            changed.share_observations = share_observations;
        }
        if let Some(change) = &self.auto_ban {
            let ban = &mut changed.auto_ban;
            ban.enabled = change.enabled.unwrap_or(ban.enabled);
            ban.probe_threshold = change.probe_threshold.unwrap_or(ban.probe_threshold);
            ban.first_ban_minutes = change.first_ban_minutes.unwrap_or(ban.first_ban_minutes);
            ban.backoff_multiplier = change.backoff_multiplier.unwrap_or(ban.backoff_multiplier);
            ban.max_ban_minutes = change.max_ban_minutes.unwrap_or(ban.max_ban_minutes);
            ban.forget_after_days = change.forget_after_days.unwrap_or(ban.forget_after_days);
            ban.validate()?;
        }
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lengths(settings: &ShieldAutoBanSettings, bans: u32) -> Vec<u32> {
        (1..=bans).map(|n| settings.ban_minutes(n)).collect()
    }

    #[test]
    fn each_ban_is_longer_until_the_longest() {
        let default = ShieldAutoBanSettings::default();
        assert!(!default.enabled);
        assert_eq!(lengths(&default, 4), [60, 1_440, 10_080, 10_080]);

        let doubling = ShieldAutoBanSettings {
            first_ban_minutes: 10,
            backoff_multiplier: 2,
            max_ban_minutes: 60,
            ..default.clone()
        };
        assert_eq!(lengths(&doubling, 5), [10, 20, 40, 60, 60]);

        let flat = ShieldAutoBanSettings {
            backoff_multiplier: 1,
            ..default.clone()
        };
        assert_eq!(lengths(&flat, 3), [60, 60, 60]);
        // No overflow however often an address comes back.
        assert_eq!(default.ban_minutes(u32::MAX), 10_080);
        assert_eq!(default.ban_minutes(0), 60);
    }

    #[test]
    fn a_setting_out_of_range_names_itself() {
        let default = ShieldAutoBanSettings::default();
        assert_eq!(default.validate(), Ok(()));
        let refused = |change: fn(&mut ShieldAutoBanSettings)| {
            let mut settings = ShieldAutoBanSettings::default();
            change(&mut settings);
            settings.validate().unwrap_err()
        };
        assert!(refused(|s| s.probe_threshold = 0).contains("probe_threshold"));
        assert!(refused(|s| s.first_ban_minutes = 4).contains("first_ban_minutes"));
        assert!(refused(|s| s.backoff_multiplier = 0).contains("backoff_multiplier"));
        assert!(refused(|s| s.max_ban_minutes = 129_601).contains("max_ban_minutes"));
        assert!(refused(|s| s.forget_after_days = 366).contains("forget_after_days"));
        assert!(refused(|s| s.max_ban_minutes = 30).contains("shorter than the first ban"));
    }

    /// An older client sends only `share_observations`; the ban settings it
    /// does not know stay as they are.
    #[test]
    fn a_change_keeps_what_it_leaves_out() {
        let current = ShieldSettings {
            share_observations: true,
            auto_ban: ShieldAutoBanSettings {
                enabled: true,
                probe_threshold: 9,
                ..ShieldAutoBanSettings::default()
            },
        };
        let change: UpdateShieldSettingsRequest =
            serde_json::from_value(serde_json::json!({ "share_observations": false })).unwrap();
        let changed = change.apply(&current).unwrap();
        assert!(!changed.share_observations);
        assert_eq!(changed.auto_ban, current.auto_ban);

        let change: UpdateShieldSettingsRequest =
            serde_json::from_value(serde_json::json!({ "auto_ban": { "backoff_multiplier": 3 } }))
                .unwrap();
        let changed = change.apply(&current).unwrap();
        assert!(changed.share_observations && changed.auto_ban.enabled);
        assert_eq!(
            (
                changed.auto_ban.backoff_multiplier,
                changed.auto_ban.probe_threshold
            ),
            (3, 9)
        );

        let change: UpdateShieldSettingsRequest =
            serde_json::from_value(serde_json::json!({ "auto_ban": { "backoff_multiplier": 0 } }))
                .unwrap();
        assert!(change.apply(&current).is_err());
    }

    /// A misspelled setting would otherwise save nothing and answer as if
    /// it had: turning bans off with `enable` must be an error.
    #[test]
    fn a_setting_that_does_not_exist_is_refused() {
        for body in [
            serde_json::json!({ "auto_ban": { "enable": false } }),
            serde_json::json!({ "autoban": { "enabled": false } }),
        ] {
            let error = serde_json::from_value::<UpdateShieldSettingsRequest>(body.clone())
                .expect_err("an unknown field is refused");
            assert!(
                error.to_string().contains("unknown field"),
                "{body}: {error}"
            );
        }
    }

    /// Settings stored before automatic bans existed read as off.
    #[test]
    fn stored_settings_without_the_section_ban_nobody() {
        let stored: ShieldSettings =
            serde_json::from_value(serde_json::json!({ "share_observations": true })).unwrap();
        assert_eq!(stored, ShieldSettings::default());
    }
}

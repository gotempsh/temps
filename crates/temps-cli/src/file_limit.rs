// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Raise this process's open-file limit before a long-running server starts.
//!
//! Every proxied connection holds two descriptors (client and upstream), and
//! the server also keeps database, Docker, monitor and log-stream sockets
//! open: with 150 deployments it idles at 600–1,000 descriptors. Most hosts
//! start services with a soft `RLIMIT_NOFILE` of 1024 (systemd's default
//! unless the unit sets `LimitNOFILE`, and Docker's default in a container),
//! while the hard limit is far higher. At the soft limit `accept`/`connect`
//! fail with `EMFILE` and the proxy stops serving, so `serve`, `proxy` and
//! the worker agent lift the soft limit to the hard one at startup, the way
//! most network servers do. The hard limit is the operator's ceiling and is
//! never exceeded.

/// Highest soft limit this sets, even when the hard limit is larger (some
/// hosts allow `LimitNOFILE=infinity`, about a billion). Child processes
/// inherit the limit, and programs that close every possible descriptor
/// before `exec` take time proportional to it.
const MAX_SOFT_LIMIT: u64 = 1_048_576;

/// macOS rejects a soft limit above `OPEN_MAX` when the hard limit is
/// unlimited, so a failed attempt is retried with this value.
const FALLBACK_SOFT_LIMIT: u64 = 10_240;

/// Below this many descriptors after startup, a busy proxy can run out:
/// the server logs a warning that says how to raise it.
pub(crate) const LOW_LIMIT_WARNING: u64 = 8_192;

/// What [`raise_open_file_limit`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FileLimitOutcome {
    /// The soft limit was raised from `from` to `to`.
    Raised { from: u64, to: u64 },
    /// The soft limit already was as high as this process may set it.
    Unchanged { limit: u64 },
    /// The limit could not be read or raised; `limit` is the soft limit in
    /// effect, when it could be read.
    Failed { limit: Option<u64>, error: String },
}

impl FileLimitOutcome {
    /// The soft limit in effect afterwards, when known.
    pub(crate) fn effective_limit(&self) -> Option<u64> {
        match self {
            Self::Raised { to, .. } => Some(*to),
            Self::Unchanged { limit } => Some(*limit),
            Self::Failed { limit, .. } => *limit,
        }
    }
}

/// The soft limit to request, or `None` when `soft` already is at least
/// what may be set. `hard` is `None` when the hard limit is unlimited.
pub(crate) fn target_soft_limit(soft: u64, hard: Option<u64>) -> Option<u64> {
    let ceiling = hard.map_or(MAX_SOFT_LIMIT, |hard| hard.min(MAX_SOFT_LIMIT));
    (ceiling > soft).then_some(ceiling)
}

/// Lift the soft `RLIMIT_NOFILE` towards the hard limit.
#[cfg(unix)]
pub(crate) fn raise_open_file_limit() -> FileLimitOutcome {
    let mut limits = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limits` is a valid, writable `rlimit` for the duration of the call.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limits) } != 0 {
        return FileLimitOutcome::Failed {
            limit: None,
            error: format!(
                "getrlimit(RLIMIT_NOFILE) failed: {}",
                std::io::Error::last_os_error()
            ),
        };
    }
    // `rlim_t` is `u64` on every target Temps ships (64-bit Linux and macOS).
    let as_limit =
        |value: libc::rlim_t| -> Option<u64> { (value != libc::RLIM_INFINITY).then_some(value) };
    let soft = as_limit(limits.rlim_cur).unwrap_or(u64::MAX);
    let hard = as_limit(limits.rlim_max);
    let Some(target) = target_soft_limit(soft, hard) else {
        return FileLimitOutcome::Unchanged { limit: soft };
    };

    let set_soft = |value: u64| -> std::io::Result<()> {
        let requested = libc::rlimit {
            rlim_cur: value,
            rlim_max: limits.rlim_max,
        };
        // SAFETY: `requested` is a valid `rlimit` read by the kernel only.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &requested) } == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    };
    match set_soft(target) {
        Ok(()) => FileLimitOutcome::Raised {
            from: soft,
            to: target,
        },
        Err(first) => {
            let fallback = target.min(FALLBACK_SOFT_LIMIT);
            if fallback > soft && set_soft(fallback).is_ok() {
                return FileLimitOutcome::Raised {
                    from: soft,
                    to: fallback,
                };
            }
            FileLimitOutcome::Failed {
                limit: Some(soft),
                error: format!(
                    "setrlimit(RLIMIT_NOFILE) from {soft} to {target} (hard limit {}) failed: {first}",
                    hard.map_or_else(|| "unlimited".to_string(), |hard| hard.to_string())
                ),
            }
        }
    }
}

#[cfg(not(unix))]
pub(crate) fn raise_open_file_limit() -> FileLimitOutcome {
    FileLimitOutcome::Failed {
        limit: None,
        error: "open-file limits are not adjustable on this platform".to_string(),
    }
}

/// Raise the limit and log the outcome for the server command `command`.
pub(crate) fn raise_and_report(command: &str) {
    let outcome = raise_open_file_limit();
    match &outcome {
        FileLimitOutcome::Raised { from, to } => tracing::info!(
            command,
            from,
            to,
            "Raised the open-file limit (RLIMIT_NOFILE) from {from} to {to}"
        ),
        FileLimitOutcome::Unchanged { limit } => tracing::debug!(
            command,
            limit,
            "Open-file limit (RLIMIT_NOFILE) already at {limit}"
        ),
        FileLimitOutcome::Failed { limit, error } => tracing::warn!(
            command,
            limit = ?limit,
            error = %error,
            "Could not raise the open-file limit (RLIMIT_NOFILE)"
        ),
    }
    if let Some(limit) = outcome.effective_limit() {
        if limit < LOW_LIMIT_WARNING {
            tracing::warn!(
                command,
                limit,
                recommended = LOW_LIMIT_WARNING,
                "Temps can open at most {limit} files and sockets, which a busy proxy \
                 exhausts (connections then fail with 'Too many open files'). This is the \
                 hard limit Temps inherited, and only whoever starts it can raise that: \
                 `LimitNOFILE=65536` in the systemd unit, `--ulimit nofile=65536:65536` \
                 for docker run, or, when started from a shell, an administrator raising \
                 the user's hard limit (`nofile` in /etc/security/limits.conf) followed by \
                 a new login session. An unprivileged shell cannot raise its own hard limit."
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_soft_limit_is_raised_to_the_hard_limit() {
        assert_eq!(target_soft_limit(1_024, Some(524_288)), Some(524_288));
        assert_eq!(target_soft_limit(1_024, Some(4_096)), Some(4_096));
    }

    #[test]
    fn a_limit_already_at_the_ceiling_is_left_alone() {
        assert_eq!(target_soft_limit(524_288, Some(524_288)), None);
        assert_eq!(target_soft_limit(65_536, Some(1_024)), None);
        assert_eq!(target_soft_limit(MAX_SOFT_LIMIT, None), None);
    }

    #[test]
    fn a_huge_or_unlimited_hard_limit_is_capped() {
        assert_eq!(
            target_soft_limit(1_024, Some(1_073_741_816)),
            Some(MAX_SOFT_LIMIT)
        );
        assert_eq!(target_soft_limit(1_024, None), Some(MAX_SOFT_LIMIT));
    }

    #[test]
    fn the_effective_limit_is_what_the_process_ends_up_with() {
        assert_eq!(
            FileLimitOutcome::Raised { from: 1, to: 9 }.effective_limit(),
            Some(9)
        );
        assert_eq!(
            FileLimitOutcome::Unchanged { limit: 7 }.effective_limit(),
            Some(7)
        );
        assert_eq!(
            FileLimitOutcome::Failed {
                limit: None,
                error: String::new()
            }
            .effective_limit(),
            None
        );
    }

    /// Lowers this test process's soft limit to 1024 (well under any CI
    /// hard limit) and checks the server-side raise lifts it again.
    #[cfg(unix)]
    #[test]
    fn raising_lifts_a_low_soft_limit_of_this_process() {
        let mut limits = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limits) },
            0
        );
        if limits.rlim_max != libc::RLIM_INFINITY && limits.rlim_max <= 1_024 {
            eprintln!("Skipping: hard RLIMIT_NOFILE is only {}", limits.rlim_max);
            return;
        }
        let lowered = libc::rlimit {
            rlim_cur: 1_024,
            rlim_max: limits.rlim_max,
        };
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lowered) }, 0);

        let outcome = raise_open_file_limit();

        let FileLimitOutcome::Raised { from, to } = outcome else {
            panic!("expected the limit to be raised, got {outcome:?}");
        };
        assert_eq!(from, 1_024);
        assert!(to > 1_024, "raised only to {to}");
        let mut after = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut after) },
            0
        );
        assert_eq!(after.rlim_cur, to);
        assert_eq!(
            after.rlim_max, limits.rlim_max,
            "the hard limit is untouched"
        );
    }
}

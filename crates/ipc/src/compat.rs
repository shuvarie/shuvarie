//! What a client and a daemon have to agree on to be worth connecting.
//!
//! Two questions, and they are different:
//!
//! - **Protocol.** Strict, and `Hello` refuses on no overlap. Postcard is not
//!   self-describing, so "same protocol" has to mean "same schema"; there is no half-way house.
//! - **Version and environment.** Tolerant, because neither is a reason to refuse. A client one
//!   patch behind an already-running daemon works fine; the daemon just may not have the code the
//!   client was built with. The same goes for its environment: the daemon reads provider keys and
//!   runs `run_shell` with *its own* environment, not the terminal's, and a client that noticed the
//!   difference is the only one that can say so.
//!
//! So this module produces warnings, never refusals, and the caller decides where to show them.
//! Both halves live here — beside the protocol range in [`crate::control`] — because a client and a
//! server that disagreed about what counts as skew would each be confident and one of them wrong.

use crate::control::ServerInfo;

/// This binary's version, as the wire compares it.
///
/// The crate version rather than the display label: `vdebug-<hash>` is for humans looking at one
/// terminal, and two builds from the same commit should compare equal rather than differ by a hash.
pub fn client_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// The environment a daemon would inherit, reduced to something comparable.
///
/// A hash of the provider-relevant variables — never the values, which are secrets. The value is
/// hashed rather than merely checked for presence so that *rotating* a key counts as drift: the
/// daemon holds the value it was started with, and a client that has exported a new one should hear
/// that `server restart` is needed.
///
/// `PATH` and `SHELL` are in it because `run_shell` is part of what the daemon does, and a `PATH`
/// that differs between the terminal and the daemon is the classic "command not found in here but
/// fine in my shell" report.
///
/// Both sides compute this independently and the strings are compared, so it must be stable across
/// processes and platforms: a fixed variable list in a fixed order, FNV-1a over the bytes (the same
/// reason [`crate::paths`] hand-rolls its hash — `DefaultHasher` is explicitly unordered across
/// releases).
pub fn env_fingerprint() -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    for name in fingerprinted_variables() {
        feed(name.as_bytes());
        feed(b"=");
        match std::env::var_os(&name) {
            // The value is hashed, never kept: `feed` is the only thing that sees it.
            Some(value) => {
                feed(b"set:");
                feed(value.to_string_lossy().as_bytes());
            }
            None => feed(b"unset"),
        }
        feed(b";");
    }
    format!("{hash:016x}")
}

/// The variable names [`env_fingerprint`] covers, sorted and deduplicated.
///
/// The shell-ish ones first, then every key variable the catalog names. A provider the catalog
/// knows about but the user does not use still contributes "unset", which is constant and therefore
/// harmless — it costs a few bytes of hashing and buys the property that the list does not depend on
/// which providers happen to be configured.
pub fn fingerprinted_variables() -> Vec<String> {
    let mut names = vec!["PATH".to_string(), "SHELL".to_string(), "HOME".to_string()];
    names.extend(shuvarie_core::provider_env::key_variables());
    names.sort();
    names.dedup();
    names
}

/// How a daemon and this client differ, and why it matters.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Skew {
    /// The daemon's crate version, when it differs from ours.
    pub version: Option<String>,
    /// The daemon was started in an environment that differs from this one.
    pub env: bool,
}

impl Skew {
    /// Whether anything is worth saying.
    pub fn is_empty(&self) -> bool {
        self.version.is_none() && !self.env
    }

    /// Compares a daemon's `Welcome` with this client, both ways round.
    ///
    /// Deliberately symmetric: a client ahead of its daemon and a daemon ahead of its client are the
    /// same situation — one of the two is a build the other does not know — and the honest advice is
    /// the same. `shuvarie update` replaces the client and stops the daemon, so whichever side is
    /// newer, running it settles both.
    pub fn of(info: &ServerInfo, our_fingerprint: &str) -> Self {
        Self {
            version: (info.version != client_version()).then(|| info.version.clone()),
            // An older daemon reports no fingerprint at all (the field is `#[serde(default)]`), and
            // an empty one must not read as "your environment is different": absence is not drift.
            env: !info.env_fingerprint.is_empty() && info.env_fingerprint != our_fingerprint,
        }
    }

    /// One line per difference, for a log, a popup or a status row.
    ///
    /// Each names the command that fixes it, because "there is a mismatch" is not advice.
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(version) = &self.version {
            // Which way round the two are decides the advice: restarting is enough when the daemon
            // is the old one, and pointless when it is the new one.
            let ours = client_version();
            out.push(match version_cmp(version, ours) {
                std::cmp::Ordering::Less => format!(
                    "the running server is {version}, older than this client ({ours}). \
                     Run `shuvarie server restart` to pick up the new binary."
                ),
                std::cmp::Ordering::Greater => format!(
                    "the running server is {version}, newer than this client ({ours}). \
                     Restart it (`shuvarie server restart`) or run `shuvarie update`."
                ),
                // Same version text, so the difference is a `vdebug-` label or a build stamp the
                // wire does not carry; there is nothing useful to add.
                std::cmp::Ordering::Equal => format!(
                    "the running server reports version {version}, which does not match this \
                     client's build. Run `shuvarie server restart` if something looks stale."
                ),
            });
        }
        if self.env {
            // The consequences are concrete and worth naming: two features read the daemon's
            // environment, and a user who does not know that will debug the wrong process.
            out.push(
                "the running server was started with a different environment. Provider keys and \
                 `run_shell` use the *server's* environment, so keys exported since it started are \
                 not in effect. Run `shuvarie server restart` to hand it this one."
                    .to_string(),
            );
        }
        out
    }
}

/// Orders two version strings, treating anything unparsable as equal.
///
/// The wire carries the crate version, which is semver, but a hand-built daemon may report anything
/// and a wrong order would give the wrong advice — so a string that will not parse is "same" rather
/// than a guess.
fn version_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    match (semver_core(a), semver_core(b)) {
        (Some(a), Some(b)) => a.cmp(&b),
        _ => std::cmp::Ordering::Equal,
    }
}

/// The `major.minor.patch` triple of a version string, if it has one.
///
/// Parsed by hand rather than through `semver`: this is the wire's comparison of two opaque strings,
/// and a dependency on a full semver parser for three integers is not worth the graph. A pre-release
/// or build suffix is ignored, which is right — `1.2.3-rc1` and `1.2.3` are the same protocol and the
/// same code paths.
fn semver_core(version: &str) -> Option<(u64, u64, u64)> {
    let core = version.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    Some((major, minor, patch))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(version: &str, env_fingerprint: &str) -> ServerInfo {
        ServerInfo {
            version: version.to_string(),
            env_fingerprint: env_fingerprint.to_string(),
            ..ServerInfo::default()
        }
    }

    #[test]
    fn a_matching_daemon_says_nothing() {
        let ours = env_fingerprint();
        let skew = Skew::of(&info(client_version(), &ours), &ours);
        assert!(skew.is_empty(), "{skew:?}");
        assert!(skew.warnings().is_empty());
    }

    #[test]
    fn a_daemon_without_a_fingerprint_is_not_drift() {
        // A daemon built before `env_fingerprint` existed reports `""`; that is absence, not a
        // difference, and warning about it would put a permanent complaint in front of a user who
        // has nothing to fix.
        let skew = Skew::of(&info(client_version(), ""), &env_fingerprint());
        assert!(!skew.env);
        assert!(skew.warnings().is_empty());
    }

    #[test]
    fn a_different_fingerprint_names_the_two_features_it_affects() {
        let skew = Skew::of(
            &info(client_version(), "0000000000000000"),
            &env_fingerprint(),
        );
        assert!(skew.env);
        let warnings = skew.warnings();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("run_shell"), "{}", warnings[0]);
        assert!(warnings[0].contains("server restart"), "{}", warnings[0]);
    }

    #[test]
    fn the_advice_depends_on_which_side_is_older() {
        let ours = env_fingerprint();
        let older = Skew::of(&info("0.0.1", &ours), &ours);
        assert!(older.warnings()[0].contains("older than this client"));

        let newer = Skew::of(&info("999.0.0", &ours), &ours);
        assert!(newer.warnings()[0].contains("newer than this client"));

        // Unparsable is "same" rather than a wrong direction.
        let odd = Skew::of(&info("not-a-version", &ours), &ours);
        assert!(odd.warnings()[0].contains("does not match this client's build"));
    }

    #[test]
    fn a_pre_release_compares_equal_to_its_release() {
        assert_eq!(
            version_cmp("1.2.3-rc1", "1.2.3"),
            std::cmp::Ordering::Equal,
            "a suffix is not a different protocol"
        );
        assert_eq!(version_cmp("1.2.4", "1.2.3"), std::cmp::Ordering::Greater);
        assert_eq!(version_cmp("1.10.0", "1.9.0"), std::cmp::Ordering::Greater);
    }

    #[test]
    fn the_fingerprint_is_stable_and_hides_values() {
        let first = env_fingerprint();
        let second = env_fingerprint();
        assert_eq!(first, second, "the same environment hashes the same");
        assert_eq!(first.len(), 16, "a fixed-width hex digest");
        assert!(first.chars().all(|c| c.is_ascii_hexdigit()));
        // The point of hashing: no variable's value can appear in the digest.
        for name in fingerprinted_variables() {
            if let Ok(value) = std::env::var(&name)
                && value.len() > 6
            {
                assert!(
                    !first.contains(&value),
                    "{name} leaked into the fingerprint"
                );
            }
        }
    }

    #[test]
    fn the_variable_list_is_sorted_deduplicated_and_covers_the_provider_keys() {
        let names = fingerprinted_variables();
        let mut sorted = names.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(
            names, sorted,
            "a stable order is what makes the hash comparable"
        );
        for expected in ["PATH", "SHELL", "HOME"] {
            assert!(names.contains(&expected.to_string()), "missing {expected}");
        }
        // Every key variable the catalog names is covered, so a provider key exported into the
        // daemon's environment but not this one is drift.
        for key in shuvarie_core::provider_env::key_variables() {
            assert!(names.contains(&key), "missing provider key variable {key}");
        }
    }
}

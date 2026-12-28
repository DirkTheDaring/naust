//! Sans-I/O state machine for pull-through proxy tag revalidation.
//!
//! Separates protocol/freshness decision logic (`TtlSeconds`, `AlwaysRevalidate`,
//! `304 Not Modified`, `HEAD 200 OK` same vs. changed digest, local manifest
//! eviction recovery) from async HTTP/storage I/O so every transition is
//! exhaustive and unit-testable without network or filesystem mocks.

use crate::registry::digest::Digest;
use crate::upstream::TagMeta;

#[derive(Clone, Debug, PartialEq, Eq)]
enum State {
    Initial,
    AwaitingHead,
    AwaitingLocalPresence {
        etag: Option<String>,
        upstream_digest: Option<Digest>,
    },
    AwaitingBody,
    Done,
}

/// Next I/O action requested by [`TagRevalidationMachine`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RevalidationAction {
    /// Send a conditional `HEAD` to upstream with optional `If-None-Match`.
    SendHead { if_none_match: Option<String> },
    /// Check whether `digest` still exists in local `cache_storage`.
    CheckLocalManifest { digest: Digest },
    /// Send a `GET` to upstream to fetch and cache the manifest body.
    FetchManifestBody,
    /// Revalidation complete. `fetched_body == true` means a cache miss occurred.
    Finish {
        fetched_body: bool,
        update_meta: Option<TagMeta>,
    },
}

/// External I/O event fed into [`TagRevalidationMachine`].
#[derive(Clone, Debug)]
pub(crate) enum RevalidationEvent {
    HeadNotModified {
        etag: Option<String>,
        digest: Option<Digest>,
    },
    HeadOk {
        etag: Option<String>,
        digest: Option<Digest>,
    },
    LocalManifestChecked {
        present: bool,
    },
    BodyFetched {
        digest: Digest,
        etag: Option<String>,
    },
}

pub(crate) struct TagRevalidationMachine {
    ttl_secs: u64,
    always_revalidate: bool,
    now_unix: u64,
    local_digest: Option<Digest>,
    cached_meta: Option<TagMeta>,
    state: State,
}

impl TagRevalidationMachine {
    pub(crate) fn new(
        ttl_secs: u64,
        always_revalidate: bool,
        now_unix: u64,
        local_digest: Option<Digest>,
        cached_meta: Option<TagMeta>,
    ) -> Self {
        Self {
            ttl_secs,
            always_revalidate,
            now_unix,
            local_digest,
            cached_meta,
            state: State::Initial,
        }
    }

    fn next_expiry(&self) -> u64 {
        if self.always_revalidate {
            self.now_unix
        } else {
            self.now_unix.saturating_add(self.ttl_secs)
        }
    }

    /// Starts the machine and returns the first action to execute.
    pub(crate) fn start(&mut self) -> RevalidationAction {
        debug_assert_eq!(self.state, State::Initial);

        if !self.always_revalidate
            && let (Some(d), Some(m)) = (&self.local_digest, &self.cached_meta)
            && m.expires_at_unix > self.now_unix
            && m.digest == d.as_str()
        {
            self.state = State::Done;
            return RevalidationAction::Finish {
                fetched_body: false,
                update_meta: None,
            };
        }

        if self.local_digest.is_none() {
            self.state = State::AwaitingBody;
            return RevalidationAction::FetchManifestBody;
        }

        let if_none_match = self.cached_meta.as_ref().and_then(|m| m.etag.clone());
        self.state = State::AwaitingHead;
        RevalidationAction::SendHead { if_none_match }
    }

    /// Advances the state machine with the outcome of the previous action.
    pub(crate) fn on_event(&mut self, event: RevalidationEvent) -> RevalidationAction {
        let prev = std::mem::replace(&mut self.state, State::Done);
        match (prev, event) {
            (State::AwaitingHead, RevalidationEvent::HeadNotModified { etag, digest }) => {
                // RFC 9110 §15.4.5: a 304 response may omit ETag; preserve the
                // previously cached ETag so subsequent pulls keep sending If-None-Match.
                let merged_etag =
                    etag.or_else(|| self.cached_meta.as_ref().and_then(|m| m.etag.clone()));
                if let Some(local) = self.local_digest.clone() {
                    self.state = State::AwaitingLocalPresence {
                        etag: merged_etag,
                        upstream_digest: digest,
                    };
                    RevalidationAction::CheckLocalManifest { digest: local }
                } else {
                    self.state = State::AwaitingBody;
                    RevalidationAction::FetchManifestBody
                }
            }
            (State::AwaitingHead, RevalidationEvent::HeadOk { etag, digest }) => {
                match (&self.local_digest, &digest) {
                    (Some(local), Some(up)) if local.hex() == up.hex() => {
                        self.state = State::AwaitingLocalPresence {
                            etag,
                            upstream_digest: digest,
                        };
                        RevalidationAction::CheckLocalManifest {
                            digest: local.clone(),
                        }
                    }
                    _ => {
                        self.state = State::AwaitingBody;
                        RevalidationAction::FetchManifestBody
                    }
                }
            }
            (State::AwaitingHead, RevalidationEvent::BodyFetched { digest, etag }) => {
                self.state = State::Done;
                RevalidationAction::Finish {
                    fetched_body: true,
                    update_meta: Some(TagMeta {
                        digest: digest.as_str(),
                        expires_at_unix: self.next_expiry(),
                        etag,
                    }),
                }
            }
            (
                State::AwaitingLocalPresence {
                    etag,
                    upstream_digest,
                },
                RevalidationEvent::LocalManifestChecked { present: true },
            ) => {
                let d = self.local_digest.clone().or(upstream_digest);
                let update_meta = d.map(|digest| TagMeta {
                    digest: digest.as_str(),
                    expires_at_unix: self.next_expiry(),
                    etag,
                });
                self.state = State::Done;
                RevalidationAction::Finish {
                    fetched_body: false,
                    update_meta,
                }
            }
            (
                State::AwaitingLocalPresence { .. },
                RevalidationEvent::LocalManifestChecked { present: false },
            ) => {
                self.state = State::AwaitingBody;
                RevalidationAction::FetchManifestBody
            }
            (State::AwaitingBody, RevalidationEvent::BodyFetched { digest, etag }) => {
                self.state = State::Done;
                RevalidationAction::Finish {
                    fetched_body: true,
                    update_meta: Some(TagMeta {
                        digest: digest.as_str(),
                        expires_at_unix: self.next_expiry(),
                        etag,
                    }),
                }
            }
            // Any unexpected transition fails safe by finishing without mutating metadata.
            (_, _) => {
                self.state = State::Done;
                RevalidationAction::Finish {
                    fetched_body: false,
                    update_meta: None,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d1() -> Digest {
        Digest::parse("sha256:1111111111111111111111111111111111111111111111111111111111111111")
            .unwrap()
    }

    fn d2() -> Digest {
        Digest::parse("sha256:2222222222222222222222222222222222222222222222222222222222222222")
            .unwrap()
    }

    #[test]
    fn fresh_ttl_returns_immediate_hit() {
        let mut sm = TagRevalidationMachine::new(
            600,
            false,
            1000,
            Some(d1()),
            Some(TagMeta {
                digest: d1().as_str(),
                expires_at_unix: 1500,
                etag: Some("\"e1\"".into()),
            }),
        );
        assert_eq!(
            sm.start(),
            RevalidationAction::Finish {
                fetched_body: false,
                update_meta: None,
            }
        );
    }

    #[test]
    fn cold_miss_fetches_body_directly() {
        let mut sm = TagRevalidationMachine::new(600, false, 1000, None, None);
        assert_eq!(sm.start(), RevalidationAction::FetchManifestBody);
        let done = sm.on_event(RevalidationEvent::BodyFetched {
            digest: d1(),
            etag: Some("\"e1\"".into()),
        });
        assert_eq!(
            done,
            RevalidationAction::Finish {
                fetched_body: true,
                update_meta: Some(TagMeta {
                    digest: d1().as_str(),
                    expires_at_unix: 1600,
                    etag: Some("\"e1\"".into()),
                }),
            }
        );
    }

    #[test]
    fn always_revalidate_ignores_fresh_ttl_and_handles_304_and_changed_head() {
        // 1. 304 Not Modified with local manifest present -> hit
        let mut sm = TagRevalidationMachine::new(
            600,
            true,
            1000,
            Some(d1()),
            Some(TagMeta {
                digest: d1().as_str(),
                expires_at_unix: 9999,
                etag: Some("\"e1\"".into()),
            }),
        );
        assert_eq!(
            sm.start(),
            RevalidationAction::SendHead {
                if_none_match: Some("\"e1\"".into()),
            }
        );
        assert_eq!(
            sm.on_event(RevalidationEvent::HeadNotModified {
                etag: Some("\"e1\"".into()),
                digest: Some(d1()),
            }),
            RevalidationAction::CheckLocalManifest { digest: d1() }
        );
        assert_eq!(
            sm.on_event(RevalidationEvent::LocalManifestChecked { present: true }),
            RevalidationAction::Finish {
                fetched_body: false,
                update_meta: Some(TagMeta {
                    digest: d1().as_str(),
                    expires_at_unix: 1000,
                    etag: Some("\"e1\"".into()),
                }),
            }
        );

        // 2. HEAD 200 OK with new digest d2 -> must fetch body!
        let mut sm2 = TagRevalidationMachine::new(0, true, 1000, Some(d1()), None);
        assert_eq!(
            sm2.start(),
            RevalidationAction::SendHead {
                if_none_match: None,
            }
        );
        assert_eq!(
            sm2.on_event(RevalidationEvent::HeadOk {
                etag: Some("\"e2\"".into()),
                digest: Some(d2()),
            }),
            RevalidationAction::FetchManifestBody
        );
        assert_eq!(
            sm2.on_event(RevalidationEvent::BodyFetched {
                digest: d2(),
                etag: Some("\"e2\"".into()),
            }),
            RevalidationAction::Finish {
                fetched_body: true,
                update_meta: Some(TagMeta {
                    digest: d2().as_str(),
                    expires_at_unix: 1000,
                    etag: Some("\"e2\"".into()),
                }),
            }
        );
    }

    #[test]
    fn evicted_local_manifest_after_304_triggers_body_fetch() {
        let mut sm = TagRevalidationMachine::new(300, false, 2000, Some(d1()), None);
        assert_eq!(
            sm.start(),
            RevalidationAction::SendHead {
                if_none_match: None,
            }
        );
        assert_eq!(
            sm.on_event(RevalidationEvent::HeadNotModified {
                etag: None,
                digest: Some(d1()),
            }),
            RevalidationAction::CheckLocalManifest { digest: d1() }
        );
        assert_eq!(
            sm.on_event(RevalidationEvent::LocalManifestChecked { present: false }),
            RevalidationAction::FetchManifestBody
        );
    }

    #[test]
    fn not_modified_without_etag_preserves_cached_etag() {
        let mut sm = TagRevalidationMachine::new(
            600,
            true,
            1000,
            Some(d1()),
            Some(TagMeta {
                digest: d1().as_str(),
                expires_at_unix: 1000,
                etag: Some("\"cached-etag\"".into()),
            }),
        );
        assert_eq!(
            sm.start(),
            RevalidationAction::SendHead {
                if_none_match: Some("\"cached-etag\"".into()),
            }
        );
        assert_eq!(
            sm.on_event(RevalidationEvent::HeadNotModified {
                etag: None,
                digest: Some(d1()),
            }),
            RevalidationAction::CheckLocalManifest { digest: d1() }
        );
        assert_eq!(
            sm.on_event(RevalidationEvent::LocalManifestChecked { present: true }),
            RevalidationAction::Finish {
                fetched_body: false,
                update_meta: Some(TagMeta {
                    digest: d1().as_str(),
                    expires_at_unix: 1000,
                    etag: Some("\"cached-etag\"".into()),
                }),
            }
        );
    }
}

//! Per-session attachment tray shared by the terminal and browser clients.
//!
//! Tracks in-flight uploads (by protocol `tag`), completed staged attachments
//! (each with a client-local monotonic `slot`, never keyed solely by SHA-256 so
//! duplicate picks can be detached independently), and prompt-in-flight
//! attachment metadata so refused prompts restore their attachments in order.
use lh_core::media::{FILES_LIMIT, Media};
use lh_session::protocol::{Attached, Uploaded, UploadedKind};
use std::collections::BTreeMap;

/// An in-flight `Up::Upload` waiting for `Down::Uploaded` or `Down::Failed`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingUpload {
    pub session: String,
    pub name: String,
}

/// One completed upload staged for a session's next prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Staged {
    /// Client-local monotonic identifier so duplicate picks of the same file
    /// can be detached independently.
    pub slot: u64,
    pub file: Uploaded,
}

/// Pure, portable attachment tray state for one client across sessions.
#[derive(Clone, Debug, Default)]
pub struct Tray {
    next_slot: u64,
    pending: BTreeMap<u64, PendingUpload>,
    staged: BTreeMap<String, Vec<Staged>>,
    /// Attachments carried by an unresolved prompt of a session, kept so a
    /// refusal restores exact `Uploaded` metadata even across reconnect replays.
    in_flight: BTreeMap<String, Vec<Uploaded>>,
}

impl Tray {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of staged + in-flight uploads for `session`.
    pub fn count(&self, session: &str) -> usize {
        self.staged(session)
            .len()
            .saturating_add(self.uploading_count(session))
    }

    /// Whether `session` has room for another attachment within `FILES_LIMIT`.
    pub fn can_add(&self, session: &str) -> bool {
        self.count(session) < FILES_LIMIT
    }

    /// Records an in-flight upload under protocol `tag`.
    pub fn start_upload(
        &mut self,
        tag: u64,
        session: String,
        name: String,
    ) -> Result<(), &'static str> {
        if !self.can_add(&session) {
            return Err("file limit reached");
        }
        self.pending.insert(tag, PendingUpload { session, name });
        Ok(())
    }

    /// Releases an in-flight upload slot (for example when a local read or HTTP
    /// POST failed before reaching the owner).
    pub fn cancel_upload(&mut self, tag: u64) -> Option<PendingUpload> {
        self.pending.remove(&tag)
    }

    /// Completes an in-flight upload on `Down::Uploaded`, staging it on
    /// `session` with a fresh unique `slot`.
    pub fn finish_upload(&mut self, tag: u64, session: &str, file: Uploaded) -> Option<&Staged> {
        self.pending.remove(&tag)?;
        let list = self.staged.entry(session.to_owned()).or_default();
        if list.len() >= FILES_LIMIT {
            return None;
        }
        self.next_slot = self.next_slot.saturating_add(1);
        list.push(Staged {
            slot: self.next_slot,
            file,
        });
        list.last()
    }

    /// Completes a failed in-flight upload on `Down::Failed`, returning its
    /// pending metadata if `tag` belonged to an upload.
    pub fn fail_upload(&mut self, tag: u64) -> Option<PendingUpload> {
        self.pending.remove(&tag)
    }

    /// Staged files for `session`, in the order they arrived.
    pub fn staged(&self, session: &str) -> &[Staged] {
        self.staged.get(session).map_or(&[], Vec::as_slice)
    }

    /// Whether `session` has any upload still in flight.
    pub fn uploading(&self, session: &str) -> bool {
        self.pending
            .values()
            .any(|upload| upload.session == session)
    }

    /// Number of uploads still in flight for `session`.
    pub fn uploading_count(&self, session: &str) -> usize {
        self.pending
            .values()
            .filter(|upload| upload.session == session)
            .count()
    }

    /// Removes the exact staged attachment matching `slot`.
    pub fn detach_slot(&mut self, session: &str, slot: u64) -> Option<Staged> {
        let files = self.staged.get_mut(session)?;
        let at = files.iter().position(|item| item.slot == slot)?;
        let removed = files.remove(at);
        if files.is_empty() {
            self.staged.remove(session);
        }
        Some(removed)
    }

    /// Backwards-compatible fallback: removes the first staged attachment with
    /// matching SHA-256 `id`.
    pub fn detach_id(&mut self, session: &str, id: &str) -> Option<Staged> {
        let files = self.staged.get_mut(session)?;
        let at = files.iter().position(|item| item.file.id == id)?;
        let removed = files.remove(at);
        if files.is_empty() {
            self.staged.remove(session);
        }
        Some(removed)
    }

    /// Removes all staged attachments for `session`, returning how many were
    /// removed.
    pub fn detach_all(&mut self, session: &str) -> usize {
        self.staged.remove(session).map_or(0, |files| files.len())
    }

    /// Takes all staged attachments for `session` to send with a prompt,
    /// recording their metadata in `in_flight` until the prompt settles or is
    /// refused.
    pub fn take_for_prompt(&mut self, session: &str) -> Vec<Attached> {
        self.in_flight.remove(session);
        let taken = self.staged.remove(session).unwrap_or_default();
        if taken.is_empty() {
            return Vec::new();
        }
        let attached: Vec<Attached> = taken
            .iter()
            .map(|item| Attached {
                id: item.file.id.clone(),
                name: item.file.name.clone(),
            })
            .collect();
        let meta: Vec<Uploaded> = taken.into_iter().map(|item| item.file).collect();
        self.in_flight.insert(session.to_owned(), meta);
        attached
    }

    /// Clears `in_flight` metadata once `session`'s prompt is accepted.
    pub fn settle_prompt(&mut self, session: &str) {
        self.in_flight.remove(session);
    }

    /// Restores attachments from a refused prompt of `session` back to its
    /// staged tray in their original order (ahead of any newly staged items).
    /// Falls back to `fallback` digests if no rich metadata was recorded.
    pub fn restore_refused(&mut self, session: &str, fallback: &[Attached]) -> usize {
        let recorded = self.in_flight.remove(session);
        if fallback.is_empty() {
            return 0;
        }
        let files = recorded.unwrap_or_else(|| {
            fallback
                .iter()
                .map(|item| Uploaded {
                    id: item.id.clone(),
                    name: item.name.clone(),
                    kind: UploadedKind::Media,
                    bytes: 0,
                })
                .collect()
        });
        self.restore_files(session, files)
    }

    /// Restores withdrawn `Media` files back to `session`'s staged tray.
    pub fn restore_media(&mut self, session: &str, files: &[Media]) -> usize {
        let uploaded: Vec<Uploaded> = files
            .iter()
            .map(|media| Uploaded {
                id: media.sha256().to_owned(),
                name: media.filename(),
                kind: UploadedKind::Media,
                bytes: media.bytes(),
            })
            .collect();
        self.restore_files(session, uploaded)
    }

    /// Prepends `files` back into `session`'s staged tray, preserving order and
    /// respecting `FILES_LIMIT`.
    pub fn restore_files(&mut self, session: &str, files: Vec<Uploaded>) -> usize {
        if files.is_empty() {
            return 0;
        }
        let existing = self.staged.remove(session).unwrap_or_default();
        let mut combined =
            Vec::with_capacity(existing.len().saturating_add(files.len()).min(FILES_LIMIT));
        let mut restored = 0;
        for file in files {
            if combined.len() >= FILES_LIMIT {
                break;
            }
            self.next_slot = self.next_slot.saturating_add(1);
            combined.push(Staged {
                slot: self.next_slot,
                file,
            });
            restored += 1;
        }
        for item in existing {
            if combined.len() >= FILES_LIMIT {
                break;
            }
            combined.push(item);
        }
        if !combined.is_empty() {
            self.staged.insert(session.to_owned(), combined);
        }
        restored
    }

    /// Drops all state for a session that was deleted.
    /// Returns `true` if any staged or arriving upload was lost.
    pub fn clear_session(&mut self, session: &str) -> bool {
        let arriving = self.uploading(session);
        if arriving {
            self.pending.retain(|_, upload| upload.session != session);
        }
        let held = self
            .staged
            .remove(session)
            .is_some_and(|files| !files.is_empty());
        self.in_flight.remove(session);
        arriving || held
    }

    /// Connection dropped: in-flight uploads will never be answered, while
    /// already-uploaded staged files remain durable in the session's `objects/`.
    pub fn lost(&mut self) {
        self.pending.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::media::Kind;

    fn file(tag: &str, name: &str, bytes: usize) -> Uploaded {
        Uploaded {
            id: tag.repeat(64),
            name: name.into(),
            kind: UploadedKind::Media,
            bytes,
        }
    }

    #[test]
    fn duplicate_picks_detach_by_unique_slot() {
        let mut tray = Tray::new();
        tray.start_upload(1, "s1".into(), "shot.png".into())
            .unwrap();
        let s1 = tray
            .finish_upload(1, "s1", file("a", "shot.png", 100))
            .unwrap()
            .slot;
        tray.start_upload(2, "s1".into(), "shot.png".into())
            .unwrap();
        let s2 = tray
            .finish_upload(2, "s1", file("a", "shot.png", 100))
            .unwrap()
            .slot;
        assert_ne!(s1, s2);
        assert_eq!(tray.staged("s1").len(), 2);

        // Detaching the second slot leaves the first intact.
        let removed = tray.detach_slot("s1", s2).expect("removed slot 2");
        assert_eq!(removed.slot, s2);
        assert_eq!(tray.staged("s1").len(), 1);
        assert_eq!(tray.staged("s1")[0].slot, s1);
    }

    #[test]
    fn refused_prompt_restores_attachments_in_order() {
        let mut tray = Tray::new();
        tray.start_upload(1, "s1".into(), "a.png".into()).unwrap();
        tray.finish_upload(1, "s1", file("a", "a.png", 10));
        tray.start_upload(2, "s1".into(), "b.png".into()).unwrap();
        tray.finish_upload(2, "s1", file("b", "b.png", 20));

        let sent = tray.take_for_prompt("s1");
        assert_eq!(sent.len(), 2);
        assert!(tray.staged("s1").is_empty());

        // Refusal restores exact metadata and order.
        let restored = tray.restore_refused("s1", &sent);
        assert_eq!(restored, 2);
        let staged = tray.staged("s1");
        assert_eq!(staged.len(), 2);
        assert_eq!(
            (staged[0].file.name.as_str(), staged[0].file.bytes),
            ("a.png", 10)
        );
        assert_eq!(
            (staged[1].file.name.as_str(), staged[1].file.bytes),
            ("b.png", 20)
        );
    }

    #[test]
    fn withdrawn_media_restores_and_disconnect_keeps_staged() {
        let mut tray = Tray::new();
        tray.start_upload(1, "s1".into(), "keep.png".into())
            .unwrap();
        tray.finish_upload(1, "s1", file("a", "keep.png", 10));
        tray.start_upload(2, "s1".into(), "flying.png".into())
            .unwrap();

        tray.lost();
        assert!(!tray.uploading("s1"));
        assert_eq!(tray.staged("s1").len(), 1);

        let media = Media::new(
            Kind::Png,
            4096,
            Some((100, 100)),
            lh_core::value::Id::try_from("b".repeat(64)).unwrap(),
        )
        .unwrap()
        .named("back.png".into())
        .unwrap();
        assert_eq!(tray.restore_media("s1", &[media]), 1);
        assert_eq!(tray.staged("s1").len(), 2);
        assert_eq!(tray.staged("s1")[0].file.name, "back.png");
        assert_eq!(tray.staged("s1")[1].file.name, "keep.png");

        assert!(tray.clear_session("s1"));
        assert!(tray.staged("s1").is_empty());
        assert!(!tray.clear_session("s1"));
    }

    #[test]
    fn text_only_prompt_refusal_never_resurrects_stale_in_flight_files() {
        let mut tray = Tray::new();
        tray.start_upload(1, "s1".into(), "a.png".into()).unwrap();
        tray.finish_upload(1, "s1", file("a", "a.png", 10)).unwrap();
        let taken = tray.take_for_prompt("s1");
        assert_eq!(taken.len(), 1);

        // Next prompt carries no files: must clear prior in_flight and never restore it.
        assert!(tray.take_for_prompt("s1").is_empty());
        assert_eq!(tray.restore_refused("s1", &[]), 0);
        assert!(tray.staged("s1").is_empty());
    }
}

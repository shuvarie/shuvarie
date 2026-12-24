use super::*;

impl Store {
    /// Store attachment bytes in the content-addressed blob table (skipping
    /// blobs already present) and (re)write the metadata rows of `message_id`
    /// in attachment order. Called by the turn flow right after the user
    /// message row exists; re-calling for the same message replaces its rows.
    /// The [`shuvarie_types::Attachment`] metadata's `size` must match
    /// `content.len()` — the caller computes both from the same bytes.
    /// Persist one user message's attachments (a turn or replay): upserting
    /// each `Some` blob (missing ones keep the already-stored content) and
    /// replacing the message's metadata rows in `seq` order. A `None` byte
    /// set attaches metadata only — used when re-sending a stored attachment
    /// whose blob content could not be loaded.
    pub async fn attach_message_content(
        &mut self,
        message_id: u64,
        session_id: uuid::Uuid,
        items: &[(shuvarie_types::Attachment, Option<Vec<u8>>)],
    ) -> Result<()> {
        for (attachment, content) in items {
            if let Some(content) = content {
                self.put_blob_once(&attachment.sha256, content).await?;
            }
        }
        MessageAttachment::filter_by_message_id(message_id)
            .delete()
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        for (seq, (attachment, _)) in items.iter().enumerate() {
            toasty::create!(MessageAttachment {
                message_id,
                session_id,
                seq: seq as u64,
                kind: StoredAttachmentKind::from(attachment.kind),
                name: attachment.name.clone(),
                media_type: attachment.media_type.clone(),
                size: attachment.size,
                sha256: attachment.sha256.clone(),
            })
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        }
        self.touch_session(session_id).await?;
        Ok(())
    }

    /// Fetch one attachment blob's content by its sha256 (lowercase hex).
    /// `None` when the blob is absent (pruned with its last referencing row,
    /// or a metadata-only import): display and send paths handle a missing
    /// blob by falling back to the `[image]`-placeholder render.
    pub async fn attachment_blob(&mut self, sha256: &str) -> Result<Option<Vec<u8>>> {
        let blob = AttachmentBlob::filter_by_sha256(sha256)
            .first()
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        Ok(blob.map(|b| b.content))
    }

    /// Decode an interchange attachment's base64 content, keeping it only
    /// when it hashes to the record's `sha256`: a mismatched payload (a
    /// corrupt or tampered export) degrades to metadata-only instead of
    /// poisoning the content-addressed store.
    pub(super) fn decode_attachment_content(att: &FileAttachment) -> Option<Vec<u8>> {
        let content = BASE64_STANDARD
            .decode(att.content_base64.as_deref()?)
            .ok()?;
        (sha256_hex(&content) == att.sha256).then_some(content)
    }

    /// Insert one blob unless its sha256 is already present (content-addressed
    /// dedup across messages, sessions, and attachment re-uses).
    pub(super) async fn put_blob_once(&mut self, sha256: &str, content: &[u8]) -> Result<()> {
        let existing = AttachmentBlob::filter_by_sha256(sha256)
            .first()
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        if existing.is_none() {
            toasty::create!(AttachmentBlob {
                sha256: sha256.to_string(),
                size: content.len() as u64,
                content: content.to_vec(),
            })
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        }
        Ok(())
    }

    /// Fill every [`FileAttachment`]'s `content_base64` from the blob table
    /// when the blob exists. [`SessionFile::from_stored`] writes metadata
    /// only; the export call sites run this so an export keeps the session's
    /// attachment bytes self-contained through a lossless round trip.
    pub async fn hydrate_attachment_blobs(&mut self, file: &mut SessionFile) -> Result<()> {
        for message in &mut file.messages {
            for attachment in &mut message.attachments {
                if let Some(content) = self.attachment_blob(&attachment.sha256).await? {
                    attachment.content_base64 = Some(BASE64_STANDARD.encode(content));
                }
            }
        }
        Ok(())
    }

    /// every cascade that removes `message_attachments` rows, so a shared
    /// blob survives while its last referencing row's deletion reclaims it.
    pub(super) async fn gc_attachment_blobs(&mut self) -> Result<()> {
        toasty::sql::statement(
            "DELETE FROM attachment_blobs WHERE sha256 NOT IN \
             (SELECT DISTINCT sha256 FROM message_attachments)",
        )
        .exec(&mut self.db)
        .await
        .map_err(|e| DbError::Query(e.to_string()))?;
        Ok(())
    }
}

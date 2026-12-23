//! Exact-ID operations. Call mutations only while holding the writer lock.

use super::*;

impl Spool {
    pub fn select_record(&self, id: &str) -> io::Result<Record> {
        let mut snapshot = scan::inspect_id(&self.dir, id)?;
        if snapshot.truncated || snapshot.records.len() != 1 {
            return Err(io::Error::other("entry ID is missing, ambiguous, or exceeds the inspection limit"));
        }
        Ok(snapshot.records.remove(0))
    }

    pub async fn verify_record(&self, record: &Record) -> Result<(), &'static str> {
        if record.problem.is_some() {
            return Err("invalid_queue_entry");
        }
        let mut entry = record.entry.clone().ok_or("missing_metadata")?;
        let path = if record.class == Class::Legacy {
            entry.bytes_stored = Some(
                std::fs::symlink_metadata(record.path.with_extension("zst"))
                    .map_err(|_| "missing_payload")?
                    .len(),
            );
            entry.sha256 = entry.metadata.get("noark-sha256").map(String::from);
            record.path.with_extension("zst")
        } else {
            record.path.join("payload")
        };
        tokio::time::timeout(self.policy.timeout, self.verify_entry(&entry, &path))
            .await
            .map_err(|_| "verification_timeout")?
    }

    pub async fn retry(
        &self,
        id: &str,
        allow_expired: bool,
        storage: &dyn Storage,
        clock: &dyn Clock,
    ) -> io::Result<ReplayReport> {
        let mut record = self.select_record(id)?;
        self.initialize()?;
        if record.problem == Some(Problem::UnsupportedSchema) {
            return Err(io::Error::other("unsupported entry schema"));
        }
        if record.class == Class::Legacy {
            // Migration validates backups against their saved hash and establishes
            // an explicitly labelled baseline for historical JSON reports.
            self.migrate(&record).await.map_err(io::Error::other)?;
            record = self.select_record(id)?;
        }
        if let Err(reason) = self.verify_record(&record).await {
            if record.class == Class::Quarantine {
                self.incident(id, reason, clock.now())?;
            } else {
                self.quarantine(&record, reason, clock.now())?;
            }
            return Ok(ReplayReport { quarantined: vec![id.into()], ..Default::default() });
        }
        let mut entry = record.entry.ok_or(io::Error::other("missing entry metadata"))?;
        if let Some(reason) = self.ineligible(&entry, clock.now())
            && !(allow_expired && matches!(reason, "expired" | "attempts_exhausted"))
        {
            return Err(io::Error::other(reason));
        }
        let state_path = State::path_in(self.dir.parent().expect("state directory"));
        let mut state = State::load(&state_path).map_err(|_| io::Error::other("cannot load source state"))?;
        if record.class != Class::Pending {
            entry.phase = Phase::Pending;
            self.persist_at(&record.path, &entry)?;
            let target = self.entry_dir("pending", id)?;
            // Exact-ID selection proved there is no second copy, under the writer lock.
            std::fs::rename(&record.path, target)?;
            crate::durable::sync_dir(record.path.parent().expect("queue class"))?;
            crate::durable::sync_dir(&self.dir.join("pending"))?;
        }
        self.deliver(
            entry,
            storage,
            clock,
            &mut state,
            &state_path,
            tokio::time::Instant::now() + self.policy.timeout,
            true,
        )
        .await
    }

    pub fn acknowledge(&self, id: &str) -> io::Result<()> {
        let mut incidents = self.incidents()?;
        incidents.acknowledge(id)?;
        self.control_capacity(serde_json::to_vec(&incidents).expect("incident serializes").len())?;
        incidents.save(&self.dir)
    }

    pub fn discard(&self, id: &str, confirmed: bool, now: Timestamp) -> io::Result<()> {
        if !confirmed {
            return Err(io::Error::other("discard requires --confirm"));
        }
        let record = self.select_record(id)?;
        if record.problem == Some(Problem::UnsupportedSchema) {
            return Err(io::Error::other("unsupported entry schema"));
        }
        self.initialize()?;
        let metadata = std::fs::symlink_metadata(&record.path)?;
        let mut files = Vec::new();
        if metadata.is_dir() {
            for child in std::fs::read_dir(&record.path)? {
                let child = child?.path();
                if std::fs::symlink_metadata(&child)?.is_dir() {
                    return Err(io::Error::other("discard refuses nested directories"));
                }
                files.push(child);
            }
        } else {
            files.push(record.path.clone());
            if record.class == Class::Legacy {
                files.push(record.path.with_extension("zst"));
            }
        }
        // Record intentional loss before the first unlink; never touch remote objects.
        self.incident(id, "intentional_discard", now)?;
        for file in files {
            remove_if_present(&file)?;
        }
        if metadata.is_dir() {
            std::fs::remove_dir(&record.path)?;
        }
        crate::durable::sync_dir(record.path.parent().expect("queue parent"))
    }
}

#[cfg(test)]
mod tests;

use std::{
    env,
    ffi::OsStr,
    fmt::Write as _,
    fs::{self, OpenOptions},
    io::{self, BufReader, BufWriter, Write},
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::model::{Subscription, TenantDescription};

const MAX_AGE: u64 = 7 * 24 * 60 * 60;
const VERSION: u32 = 2;

pub struct Cache {
    directory: PathBuf,
    source: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    version: u32,
    #[serde(default)]
    saved_at: u64,
    source: String,
    #[serde(default)]
    pub subscriptions: Vec<Subscription>,
    #[serde(default)]
    pub descriptions: Vec<TenantDescription>,
    #[serde(default)]
    previous_subscription: Option<String>,
}

impl Cache {
    pub fn for_azure(executable: &OsStr) -> Option<Self> {
        let directory = env::var_os("AZURE_CONFIG_DIR")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                let home = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
                env::var_os(home).map(|home| PathBuf::from(home).join(".azure"))
            })?;
        Some(Self::new(directory, executable))
    }

    pub(crate) fn new(directory: PathBuf, executable: &OsStr) -> Self {
        Self {
            directory,
            source: encode_source(executable),
        }
    }

    fn read_raw(&self) -> Option<Snapshot> {
        let file = fs::File::open(self.directory.join("azc-picker-cache.json")).ok()?;
        let snapshot: Snapshot = serde_json::from_reader(BufReader::new(file)).ok()?;
        (snapshot.version == VERSION && snapshot.source == self.source).then_some(snapshot)
    }

    pub fn load(&self) -> Option<Snapshot> {
        let snapshot = self.read_raw()?;
        if snapshot.saved_at == 0 {
            return None;
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
        let age = now.checked_sub(snapshot.saved_at)?;
        (age <= MAX_AGE).then_some(snapshot)
    }

    pub fn previous_subscription(&self) -> Option<String> {
        self.read_raw()?
            .previous_subscription
            .filter(|id| !id.trim().is_empty())
    }

    pub fn save(
        &self,
        subscriptions: &[Subscription],
        descriptions: &[TenantDescription],
    ) -> io::Result<()> {
        let saved_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_secs();
        let previous_subscription = self.previous_subscription();
        self.write_record(
            saved_at,
            subscriptions,
            descriptions,
            previous_subscription.as_deref(),
        )
    }

    pub fn record_switch(
        &self,
        active_subscription_id: &str,
        previous_subscription_id: Option<&str>,
    ) -> io::Result<()> {
        let mut existing = self.read_raw();
        if let Some(snapshot) = existing.as_mut() {
            for subscription in &mut snapshot.subscriptions {
                subscription.is_default = subscription.id == active_subscription_id;
            }
        }
        let next_previous = previous_subscription_id
            .filter(|id| !id.trim().is_empty())
            .or_else(|| {
                existing
                    .as_ref()
                    .and_then(|snapshot| snapshot.previous_subscription.as_deref())
                    .filter(|id| !id.trim().is_empty())
            });
        if existing.is_none() && next_previous.is_none() {
            return Ok(());
        }
        let (saved_at, subscriptions, descriptions) = match existing.as_ref() {
            Some(snapshot) => (
                snapshot.saved_at,
                snapshot.subscriptions.as_slice(),
                snapshot.descriptions.as_slice(),
            ),
            None => (0, &[][..], &[][..]),
        };
        self.write_record(saved_at, subscriptions, descriptions, next_previous)
    }

    fn write_record(
        &self,
        saved_at: u64,
        subscriptions: &[Subscription],
        descriptions: &[TenantDescription],
        previous_subscription: Option<&str>,
    ) -> io::Result<()> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Record<'a> {
            version: u32,
            saved_at: u64,
            source: &'a str,
            subscriptions: &'a [Subscription],
            descriptions: &'a [TenantDescription],
            #[serde(skip_serializing_if = "Option::is_none")]
            previous_subscription: Option<&'a str>,
        }
        let record = Record {
            version: VERSION,
            saved_at,
            source: &self.source,
            subscriptions,
            descriptions,
            previous_subscription,
        };
        static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);
        fs::create_dir_all(&self.directory)?;
        let temporary = self.directory.join(format!(
            "azc-picker-cache.{}.{}.tmp",
            std::process::id(),
            NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&temporary)?;
        let result = (|| {
            let mut writer = BufWriter::new(file);
            serde_json::to_writer(&mut writer, &record)?;
            writer.flush()?;
            // Close before replacement so Windows does not keep the staging file locked.
            drop(writer);
            fs::rename(&temporary, self.directory.join("azc-picker-cache.json"))
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }
}

fn encode_source(executable: &OsStr) -> String {
    if let Some(utf8) = executable.to_str() {
        return format!("utf8:{utf8}");
    }

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bytes = executable.as_bytes();
        let mut encoded = String::with_capacity(6 + bytes.len() * 2);
        encoded.push_str("bytes:");
        for byte in bytes {
            let _ = write!(encoded, "{byte:02x}");
        }
        encoded
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let mut encoded = String::from("wide:");
        for unit in executable.encode_wide() {
            let _ = write!(encoded, "{unit:04x}");
        }
        encoded
    }
}

#[cfg(test)]
mod tests {
    use super::Cache;
    use crate::model::{Subscription, TenantDescription};
    use std::{
        ffi::OsStr,
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    struct Directory(PathBuf);
    impl Directory {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "azc-cache-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn subscriptions() -> Vec<Subscription> {
        serde_json::from_str(r#"[{"id":"alpha","name":"Alpha","tenantId":"tenant-a","isDefault":true},{"id":"beta","name":"Beta","tenantId":"tenant-b"}]"#).unwrap()
    }
    fn descriptions() -> Vec<TenantDescription> {
        serde_json::from_str(r#"[{"tenantId":"tenant-a","displayName":"Tenant A"},{"tenantId":"tenant-b","displayName":"Tenant B","defaultDomain":"b.example"}]"#).unwrap()
    }

    #[test]
    fn persists_subscription_ids_and_tenant_labels_for_next_run() {
        let directory = Directory::new();
        let cache = Cache::new(directory.0.clone(), OsStr::new("az"));
        cache.save(&subscriptions(), &descriptions()).unwrap();
        let restored = cache.load().unwrap();
        assert_eq!(restored.subscriptions[1].id, "beta");
        assert_eq!(restored.subscriptions[0].tenant_id, "tenant-a");
        assert!(restored.subscriptions[0].is_default);
        assert_eq!(restored.descriptions[0].display_name, "Tenant A");
        assert_eq!(restored.descriptions[1].display_name, "Tenant B");
        assert_eq!(restored.descriptions[1].default_domain, "b.example");
    }

    #[test]
    fn ignores_expired_future_corrupt_and_incompatible_snapshots() {
        let directory = Directory::new();
        let cache = Cache::new(directory.0.clone(), OsStr::new("az"));
        assert!(cache.load().is_none());
        cache.save(&subscriptions(), &descriptions()).unwrap();
        let path = directory.0.join("azc-picker-cache.json");
        let valid: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        for timestamp in [now - 8 * 24 * 60 * 60, now + 24 * 60 * 60] {
            let mut snapshot = valid.clone();
            snapshot["savedAt"] = timestamp.into();
            fs::write(&path, serde_json::to_vec(&snapshot).unwrap()).unwrap();
            assert!(cache.load().is_none());
        }
        let mut v1_numeric_source = valid.clone();
        v1_numeric_source["version"] = 1.into();
        v1_numeric_source["source"] = 12345.into();
        fs::write(&path, serde_json::to_vec(&v1_numeric_source).unwrap()).unwrap();
        assert!(cache.load().is_none());
        let mut incompatible = valid;
        incompatible["version"] = 999.into();
        fs::write(&path, serde_json::to_vec(&incompatible).unwrap()).unwrap();
        assert!(cache.load().is_none());
        fs::write(&path, b"{broken").unwrap();
        assert!(cache.load().is_none());
    }

    #[test]
    fn isolates_azure_configurations_and_executable_overrides() {
        let first = Directory::new();
        let second = Directory::new();
        let cache = Cache::new(first.0.clone(), OsStr::new("az"));
        cache.save(&subscriptions(), &descriptions()).unwrap();
        assert!(
            Cache::new(second.0.clone(), OsStr::new("az"))
                .load()
                .is_none()
        );
        assert!(
            Cache::new(first.0.clone(), OsStr::new("different-az"))
                .load()
                .is_none()
        );
    }

    #[test]
    fn failed_write_preserves_previous_snapshot() {
        let directory = Directory::new();
        let cache = Cache::new(directory.0.clone(), OsStr::new("az"));
        cache.save(&subscriptions(), &descriptions()).unwrap();
        // Failing the final rename (by blocking the destination path via a subdirectory
        // in a separate faulty cache path, or making rename fail) cleans up the staging file;
        // and when the directory cannot create the staging file, the usable cache stays intact.
        let blocked_cache = Cache::new(directory.0.join("azc-picker-cache.json"), OsStr::new("az"));
        assert!(blocked_cache.save(&[], &[]).is_err());
        assert_eq!(cache.load().unwrap().subscriptions[1].id, "beta");
    }

    #[test]
    fn stores_deterministic_string_source_and_distinguishes_non_utf8_executables() {
        let directory = Directory::new();
        let cache = Cache::new(directory.0.clone(), OsStr::new("/opt/az/bin/az"));
        cache.save(&subscriptions(), &descriptions()).unwrap();
        let raw: serde_json::Value =
            serde_json::from_slice(&fs::read(directory.0.join("azc-picker-cache.json")).unwrap())
                .unwrap();
        assert_eq!(raw["version"], 2);
        assert_eq!(raw["source"], "utf8:/opt/az/bin/az");

        let forged = Cache::new(
            directory.0.clone(),
            OsStr::new("bytes:2f6f70742f617a2f62696e2f617a"),
        );
        assert!(forged.load().is_none());

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let first = Cache::new(directory.0.clone(), OsStr::from_bytes(&[b'a', b'z', 0xfe]));
            first.save(&subscriptions(), &descriptions()).unwrap();
            let raw_bytes: serde_json::Value = serde_json::from_slice(
                &fs::read(directory.0.join("azc-picker-cache.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(raw_bytes["source"], "bytes:617afe");
            assert!(first.load().is_some());

            let second = Cache::new(directory.0.clone(), OsStr::from_bytes(&[b'a', b'z', 0xff]));
            assert!(second.load().is_none());
        }
    }

    #[test]
    fn records_previous_subscription_across_cache_updates_and_isolation() {
        let directory = Directory::new();
        let cache = Cache::new(directory.0.clone(), OsStr::new("az"));
        assert_eq!(cache.previous_subscription(), None);

        cache.record_switch("beta", Some("alpha")).unwrap();
        assert_eq!(cache.previous_subscription().as_deref(), Some("alpha"));

        // Saving picker snapshots preserves previous_subscription.
        cache.save(&subscriptions(), &descriptions()).unwrap();
        assert_eq!(cache.previous_subscription().as_deref(), Some("alpha"));
        assert!(cache.load().unwrap().subscriptions[0].is_default);

        // Recording a switch updates both previous_subscription and the cached is_default marker.
        cache.record_switch("beta", Some("alpha")).unwrap();
        assert_eq!(cache.previous_subscription().as_deref(), Some("alpha"));
        let updated_snapshot = cache.load().unwrap();
        assert!(!updated_snapshot.subscriptions[0].is_default);
        assert!(updated_snapshot.subscriptions[1].is_default);

        cache.record_switch("alpha", Some("beta")).unwrap();
        assert_eq!(cache.previous_subscription().as_deref(), Some("beta"));
        assert!(cache.load().unwrap().subscriptions[0].is_default);

        // Expired snapshot still retains previous_subscription, while source mismatch isolates it.
        let path = directory.0.join("azc-picker-cache.json");
        let mut raw: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        raw["savedAt"] = (now - 30 * 24 * 60 * 60).into();
        fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
        assert!(cache.load().is_none());
        assert_eq!(cache.previous_subscription().as_deref(), Some("beta"));
        assert_eq!(
            Cache::new(directory.0.clone(), OsStr::new("different-az")).previous_subscription(),
            None
        );

        // Concurrent save + record_switch across threads never fail with AlreadyExists on staging files.
        let shared_dir = directory.0.clone();
        std::thread::scope(|scope| {
            for i in 0..8 {
                let dir = shared_dir.clone();
                scope.spawn(move || {
                    let c = Cache::new(dir, OsStr::new("az"));
                    for _ in 0..20 {
                        if i % 2 == 0 {
                            c.save(&subscriptions(), &descriptions()).unwrap();
                        } else {
                            c.record_switch("beta", Some("alpha")).unwrap();
                        }
                    }
                });
            }
        });
        assert!(
            Cache::new(shared_dir, OsStr::new("az"))
                .previous_subscription()
                .is_some()
        );
    }
}

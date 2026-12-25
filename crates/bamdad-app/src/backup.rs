//! Portable full-store backups: profiles, subscriptions, settings and order.

use serde::{Deserialize, Serialize};

use bamdad_core::config::Store;

const FORMAT: &str = "bamdad-backup";
const VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
struct BackupFile {
    format: String,
    version: u32,
    app_version: String,
    exported_at: u64,
    store: Store,
}

pub fn serialize(store: &Store) -> Result<String, String> {
    let file = BackupFile {
        format: FORMAT.to_string(),
        version: VERSION,
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        exported_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0),
        store: store.clone(),
    };
    serde_json::to_string_pretty(&file).map_err(|error| format!("could not encode backup: {error}"))
}

/// Settings that describe this device rather than the account. Restoring them
/// from another device would silently change how this host behaves: Android
/// package ids do not exist on desktop, the kill switch/VpnService and the
/// privileged desktop tunnel are platform-specific, and window/warning choices
/// belong to the current screen and user.
pub fn keep_device_local(imported: &mut Store, current: &Store) {
    let target = &mut imported.settings;
    let local = &current.settings;
    target.split_mode = local.split_mode.clone();
    target.split_apps = local.split_apps.clone();
    target.kill_switch = local.kill_switch;
    target.tunnel_mode = local.tunnel_mode;
    target.tunnel_routes = local.tunnel_routes.clone();
    target.compact_layout = local.compact_layout;
    target.text_scale = local.text_scale.clone();
    target.custom_csd = local.custom_csd;
    target.raw_logs_warning = local.raw_logs_warning;
    target.http_warning = local.http_warning;
    target.system_proxy = local.system_proxy;
    target.dns_cache_enabled = local.dns_cache_enabled;
    target.dns_cache_ttl_secs = local.dns_cache_ttl_secs;
}

pub fn parse(text: &str) -> Result<Store, String> {
    let file: BackupFile =
        serde_json::from_str(text).map_err(|error| format!("not a Bamdad backup: {error}"))?;
    if file.format != FORMAT {
        return Err("not a Bamdad backup file".to_string());
    }
    if file.version > VERSION {
        return Err(format!(
            "backup was created by a newer Bamdad (format {})",
            file.version
        ));
    }
    Ok(file.store)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_a_store() {
        let mut store = Store::default();
        store.settings.custom_dns = "1.1.1.1".to_string();
        store.selected = Some("node".to_string());
        let text = serialize(&store).unwrap();
        let restored = parse(&text).unwrap();
        assert_eq!(restored.settings.custom_dns, "1.1.1.1");
        assert_eq!(restored.selected.as_deref(), Some("node"));
    }

    #[test]
    fn import_keeps_device_local_settings() {
        let mut current = Store::default();
        current.settings.split_mode = "include".into();
        current.settings.split_apps = vec!["com.example.app".into()];
        current.settings.kill_switch = true;
        current.settings.tunnel_mode = true;
        current.settings.compact_layout = true;
        current.settings.text_scale = "large".into();
        current.settings.custom_csd = false;
        current.settings.dns_cache_enabled = true;
        current.settings.dns_cache_ttl_secs = 120;

        let mut backup = Store::default();
        backup.settings.split_mode = "exclude".into();
        backup.settings.split_apps = vec!["com.other.app".into()];
        backup.settings.kill_switch = false;
        backup.settings.tunnel_mode = false;
        backup.settings.compact_layout = false;
        backup.settings.text_scale = "xlarge".into();
        backup.settings.custom_csd = true;
        backup.settings.dns_cache_enabled = false;
        backup.settings.dns_cache_ttl_secs = 900;

        let mut imported = parse(&serialize(&backup).unwrap()).unwrap();
        keep_device_local(&mut imported, &current);
        assert_eq!(imported.settings.split_mode, "include");
        assert_eq!(imported.settings.split_apps, vec!["com.example.app".to_string()]);
        assert!(imported.settings.kill_switch);
        assert!(imported.settings.tunnel_mode);
        assert!(imported.settings.compact_layout);
        assert_eq!(imported.settings.text_scale, "large");
        assert!(!imported.settings.custom_csd);
        assert!(imported.settings.dns_cache_enabled);
        assert_eq!(imported.settings.dns_cache_ttl_secs, 120);
    }

    #[test]
    fn rejects_other_json() {
        assert!(parse(r#"{"hello":"world"}"#).is_err());
    }
}

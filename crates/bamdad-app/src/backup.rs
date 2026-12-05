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
    fn rejects_other_json() {
        assert!(parse(r#"{"hello":"world"}"#).is_err());
    }
}

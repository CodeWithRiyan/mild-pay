//! connect_from_env() falls back to ./mild_pay.db when DATABASE_URL is unset or empty,
//! and says so in exactly one WARN line that names the file.
//!
//! Kept as the only test in its own binary: it changes the process environment,
//! working directory and global tracing subscriber.

use std::sync::{Arc, Mutex};

use sea_orm::{ConnectionTrait, DbBackend};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata, Subscriber};

/// Minimal subscriber that records the message of every WARN-or-worse event.
#[derive(Clone, Default)]
struct WarnRecorder(Arc<Mutex<Vec<String>>>);

struct MessageVisitor(String);
impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl Subscriber for WarnRecorder {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        *metadata.level() <= Level::WARN
    }
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, event: &Event<'_>) {
        let mut v = MessageVisitor(String::new());
        event.record(&mut v);
        self.0.lock().unwrap().push(v.0);
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

#[tokio::test]
async fn uses_sqlite_file_when_database_url_is_not_set() {
    let warnings = WarnRecorder::default();
    tracing::subscriber::set_global_default(warnings.clone()).unwrap();

    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("connect_from_env");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_current_dir(&dir).unwrap();
    let file = dir.join("mild_pay.db");

    for value in [None, Some(""), Some("   ")] {
        // SAFETY: single test in this binary; no other thread reads the environment.
        unsafe {
            match value {
                None => std::env::remove_var("DATABASE_URL"),
                Some(v) => std::env::set_var("DATABASE_URL", v),
            }
        }
        let _ = std::fs::remove_file(&file);
        warnings.0.lock().unwrap().clear();

        let db = mild_pay::db::connect_from_env().await.unwrap();
        assert_eq!(
            db.get_database_backend(),
            DbBackend::Sqlite,
            "DATABASE_URL={value:?}"
        );
        assert!(
            file.exists(),
            "mild_pay.db created for DATABASE_URL={value:?}"
        );

        let logged = warnings.0.lock().unwrap().clone();
        assert_eq!(logged.len(), 1, "exactly one warning, got {logged:?}");
        assert!(
            logged[0].contains(&file.display().to_string()),
            "warning names the file: {logged:?}"
        );
        db.close().await.unwrap();
    }
}

//! The documentation says what the code does: links resolve, and every
//! setting, feature, example, command, file, table and database rule it names
//! exists (and the other way round where a list claims to be complete).
//! The Rust blocks of the docs are checked separately, as doctests.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn root() -> PathBuf {
    crate_dir().join("../..").canonicalize().unwrap()
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The documents that ship with the project.
fn docs() -> Vec<PathBuf> {
    vec![
        root().join("README.md"),
        root().join("starter/README.md"),
        crate_dir().join("README.md"),
        crate_dir().join("docs/guide.md"),
        crate_dir().join("docs/architecture.md"),
    ]
}

/// Text outside of fenced code blocks, line by line.
fn prose(md: &str) -> Vec<&str> {
    let mut in_code = false;
    md.lines()
        .filter(|l| {
            if l.trim_start().starts_with("```") {
                in_code = !in_code;
                return false;
            }
            !in_code
        })
        .collect()
}

/// Contents of fenced code blocks with the given info string (e.g. "text").
fn code_blocks(md: &str, info: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current: Option<String> = None;
    for l in md.lines() {
        let t = l.trim_start();
        if let Some(rest) = t.strip_prefix("```") {
            match current.take() {
                Some(block) => out.push(block),
                None if rest.trim() == info => current = Some(String::new()),
                None => current = Some("\u{0}skip".into()),
            }
            continue;
        }
        if let Some(block) = current.as_mut() {
            block.push_str(l);
            block.push('\n');
        }
    }
    out.into_iter()
        .filter(|b| !b.starts_with('\u{0}'))
        .collect()
}

/// GitHub's heading anchors.
fn anchors(md: &str) -> BTreeSet<String> {
    prose(md)
        .into_iter()
        .filter_map(|l| {
            l.strip_prefix('#')
                .map(|h| h.trim_start_matches('#').trim())
        })
        .map(|h| {
            h.to_lowercase()
                .chars()
                .filter(|c| c.is_alphanumeric() || *c == ' ' || *c == '-' || *c == '_')
                .map(|c| if c == ' ' { '-' } else { c })
                .collect()
        })
        .collect()
}

/// `[text](target)` targets in prose.
fn links(md: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in prose(md) {
        let mut rest = line;
        while let Some(i) = rest.find("](") {
            let after = &rest[i + 2..];
            let Some(end) = after.find(')') else { break };
            out.push(after[..end].to_owned());
            rest = &after[end..];
        }
    }
    out
}

/// `` `CODE` `` spans in a line.
fn code_spans(line: &str) -> Vec<&str> {
    line.split('`').skip(1).step_by(2).collect()
}

fn rust_sources(dir: &Path) -> String {
    let mut all = String::new();
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            all.push_str(&rust_sources(&p));
        } else if p.extension().is_some_and(|x| x == "rs") {
            all.push_str(&read(&p));
        }
    }
    all
}

#[test]
fn links_and_anchors_resolve() {
    for doc in docs() {
        let md = read(&doc);
        for link in links(&md) {
            if link.starts_with("http://")
                || link.starts_with("https://")
                || link.starts_with("mailto:")
            {
                continue;
            }
            let (path, anchor) = link
                .split_once('#')
                .map(|(p, a)| (p, Some(a)))
                .unwrap_or((link.as_str(), None));
            let target = if path.is_empty() {
                doc.clone()
            } else {
                doc.parent().unwrap().join(path)
            };
            assert!(
                target.exists(),
                "{}: link {link:?} points to a missing file",
                doc.display()
            );
            if let Some(anchor) = anchor {
                let heads = anchors(&read(&target));
                assert!(
                    heads.contains(anchor),
                    "{}: anchor {link:?} not among {heads:?}",
                    doc.display()
                );
            }
        }
    }
}

/// Environment variables in a Markdown table's first column.
fn documented_env(md: &str) -> BTreeSet<String> {
    prose(md)
        .into_iter()
        .filter(|l| l.starts_with("| `"))
        .flat_map(|l| {
            let first = l.split('|').nth(1).unwrap_or_default();
            code_spans(first)
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .filter(|v| {
            v.chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
                && v.contains('_')
        })
        .collect()
}

/// Environment variables the code reads by name.
fn read_env(sources: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for pat in ["get(\"", "var(\"", "env::var(\"", "secs(\""] {
        let mut rest = sources;
        while let Some(i) = rest.find(pat) {
            let after = &rest[i + pat.len()..];
            let end = after.find('"').unwrap();
            let name = &after[..end];
            if name
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
                && name.contains('_')
            {
                out.insert(name.to_owned());
            }
            rest = &after[end..];
        }
    }
    out
}

#[test]
fn every_setting_is_documented_and_exists() {
    // mild-pay: the guide's configuration table is complete and exact
    let guide = read(&crate_dir().join("docs/guide.md"));
    let config_section = guide
        .split("## Configuration")
        .nth(1)
        .unwrap()
        .split("\n## ")
        .next()
        .unwrap();
    let documented = documented_env(config_section);
    let mut used = read_env(&rust_sources(&crate_dir().join("src")));
    used.insert("RUST_LOG".into()); // read by tracing's EnvFilter
    assert_eq!(documented, used, "guide's configuration table vs the code");

    // the README's short table only names real settings
    for var in documented_env(&read(&crate_dir().join("README.md"))) {
        assert!(
            used.contains(&var),
            "README documents {var}, which the code does not read"
        );
    }

    // starter
    let starter_doc = documented_env(&read(&root().join("starter/README.md")));
    let mut starter_used = read_env(&rust_sources(&root().join("starter/src")));
    // the real gateways' keys, read through mild-pay's MidtransConfig / XenditConfig
    starter_used.extend(
        [
            "MIDTRANS_SERVER_KEY",
            "XENDIT_SECRET_KEY",
            "XENDIT_CALLBACK_TOKEN",
        ]
        .map(String::from),
    );
    assert_eq!(starter_doc, starter_used, "starter README vs starter code");
}

#[test]
fn features_table_matches_cargo_toml() {
    let cargo = read(&crate_dir().join("Cargo.toml"));
    let features: BTreeSet<String> = cargo
        .split("[features]")
        .nth(1)
        .unwrap()
        .split("\n[")
        .next()
        .unwrap()
        .lines()
        .filter_map(|l| l.split_once(" = ").map(|(k, _)| k.trim().to_owned()))
        .filter(|k| !k.starts_with('#') && k != "default")
        .collect();
    let readme = read(&crate_dir().join("README.md"));
    let section = readme
        .split("## Features")
        .nth(1)
        .unwrap()
        .split("\n## ")
        .next()
        .unwrap();
    let documented: BTreeSet<String> = prose(section)
        .into_iter()
        .filter(|l| l.starts_with("| `"))
        .map(|l| code_spans(l)[0].to_owned())
        .collect();
    assert_eq!(documented, features);
    assert!(
        cargo.contains("default = [\"subscription\"]")
            && section.contains("| `subscription` | yes |")
    );
}

#[test]
fn every_example_exists_and_is_documented() {
    let on_disk: BTreeSet<String> = std::fs::read_dir(crate_dir().join("examples"))
        .unwrap()
        .flatten()
        .filter_map(|e| {
            e.path()
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
        })
        .collect();
    let mut mentioned = BTreeSet::new();
    for doc in docs() {
        let md = read(&doc);
        let mut rest = md.as_str();
        while let Some(i) = rest.find("--example ") {
            let name: String = rest[i + 10..]
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            mentioned.insert(name);
            rest = &rest[i + 10..];
        }
    }
    assert_eq!(mentioned, on_disk, "examples in the docs vs examples/");
}

#[test]
fn command_line_docs_match_the_binary() {
    let main = read(&crate_dir().join("src/main.rs"));
    let usage = main
        .split("usage: mild-pay <")
        .nth(1)
        .unwrap()
        .split('>')
        .next()
        .unwrap();
    let commands: BTreeSet<String> = usage
        .split('|')
        .map(|c| c.split_whitespace().next().unwrap().to_owned())
        .collect();
    for doc in [
        crate_dir().join("README.md"),
        crate_dir().join("docs/guide.md"),
    ] {
        let md = read(&doc);
        let mut documented = BTreeSet::new();
        for block in code_blocks(&md, "text") {
            for line in block.lines().filter(|l| l.starts_with("mild-pay ")) {
                documented.insert(line.split_whitespace().nth(1).unwrap().to_owned());
            }
        }
        assert_eq!(
            documented,
            commands,
            "{}: commands vs the binary's usage",
            doc.display()
        );
    }
}

#[tokio::test]
async fn architecture_names_real_files_tables_and_rules() {
    use mild_pay::migration::{Migrator, MigratorTrait};
    use sea_orm::{ConnectionTrait, Statement};

    let md = read(&crate_dir().join("docs/architecture.md"));
    // files
    for line in prose(&md) {
        for span in code_spans(line) {
            if span.starts_with("src/")
                || span.starts_with("tests/")
                || span.starts_with("examples/")
            {
                assert!(
                    crate_dir().join(span).exists(),
                    "architecture.md names {span}, which does not exist"
                );
            }
        }
    }
    // tables: exactly the ones a migrated database has
    let db = mild_pay::db::connect("sqlite::memory:").await.unwrap();
    Migrator::up(&db, None).await.unwrap();
    let real: BTreeSet<String> = db
        .query_all(Statement::from_string(
            db.get_database_backend(),
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE 'pay_%'",
        ))
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.try_get_by_index::<String>(0).unwrap())
        .collect();
    let section = md.split("## Database").nth(1).unwrap();
    let listed: BTreeSet<String> = prose(section.split("\nRules enforced").next().unwrap())
        .into_iter()
        .filter(|l| l.starts_with("| `pay_"))
        .map(|l| code_spans(l)[0].to_owned())
        .collect();
    assert_eq!(
        listed, real,
        "architecture.md's table list vs the migrated schema"
    );
    // database rules: every named trigger / constraint is created by a migration
    let migrations = rust_sources(&crate_dir().join("src/migration"));
    let rules = section
        .split("Rules enforced")
        .nth(1)
        .unwrap()
        .split("\n## ")
        .next()
        .unwrap();
    for line in prose(rules).into_iter().filter(|l| l.starts_with('|')) {
        let where_col = line.split('|').nth(2).unwrap_or_default();
        for name in code_spans(where_col)
            .into_iter()
            .filter(|n| n.starts_with("pay_"))
        {
            assert!(
                migrations.contains(name),
                "architecture.md names {name}, which no migration creates"
            );
        }
    }
}

//! Offline import of an operator-supplied MySQL export into the oxmysql namespace.
//! The server creates its unrelated core tables during normal first-start migrations.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek};
use std::path::Path;

use americasm_scripting::mysql_compat::{
    ExportBlock, ExportScanner, MAX_DUMP_BYTES, MAX_DUMP_STATEMENTS, MYSQL_SHARED_RESOURCE,
    MySqlParams, MySqlVerb, prepare_mysql_export, translate_mysql,
};
use americasm_scripting::validate_resource_sql;
use rusqlite::{Connection, OpenFlags};

// A hot journal or WAL left behind under a reused name may change what SQLite
// sees the first time the operator opens the new database.
fn require_unused(path: &Path) -> Result<(), String> {
    for suffix in ["", "-journal", "-wal", "-shm"] {
        let mut candidate = path.as_os_str().to_owned();
        candidate.push(suffix);
        match fs::symlink_metadata(candidate) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("Cannot inspect database destination".to_owned()),
            Ok(_) => return Err("Database or sidecar already exists. Choose a new file".to_owned()),
        }
    }
    Ok(())
}

// Operator dumps may contain many megabytes of rows. Keep only the schema
// and one bounded batch at a time. Keys declared after the data must still
// apply to the very first row, so collect the schema before executing INSERTs.
fn scan_export(
    file: &mut File,
    mut visit: impl FnMut(ExportBlock, &str) -> Result<(), String>,
) -> Result<blake3::Hash, String> {
    file.rewind().map_err(|_| "Cannot rewind SQL export")?;
    let mut reader = BufReader::new(file);
    let mut hash = blake3::Hasher::new();
    let mut block = String::new();
    let mut first = true;
    let mut scanner = ExportScanner::default();
    loop {
        let before = block.len();
        let limit = MAX_DUMP_BYTES + 1 - before;
        let n = reader
            .by_ref()
            .take(limit as u64)
            .read_line(&mut block)
            .map_err(|_| "Cannot read bounded UTF-8 SQL export block")?;
        if block.len() > MAX_DUMP_BYTES {
            return Err(format!("SQL export block exceeds {MAX_DUMP_BYTES} bytes"));
        }
        hash.update(&block.as_bytes()[before..]);
        if first {
            if block.starts_with('\u{feff}') {
                block.remove(0);
            }
            first = false;
        }
        let eof = n == 0;
        if !eof && !block[before..].contains(';') {
            continue;
        }
        let kind = scanner.classify(&block, eof)?;
        if kind != ExportBlock::Incomplete {
            visit(kind, &block)?;
            block.clear();
        }
        if eof {
            return Ok(hash.finalize());
        }
    }
}

fn read_schema(file: &mut File) -> Result<(Vec<String>, Option<blake3::Hash>), String> {
    let mut script = String::new();
    let len = file
        .metadata()
        .map_err(|_| "Cannot inspect SQL export")?
        .len();
    if len <= MAX_DUMP_BYTES as u64 {
        file.take(MAX_DUMP_BYTES as u64 + 1)
            .read_to_string(&mut script)
            .map_err(|_| "Cannot read SQL export as UTF-8")?;
        match prepare_mysql_export(&script) {
            Ok(statements) => return Ok((statements, None)),
            Err(e) if script.matches(';').count() < MAX_DUMP_STATEMENTS => return Err(e),
            Err(_) => script.clear(),
        }
    }
    let hash = scan_export(file, |kind, block| {
        if kind == ExportBlock::Schema {
            if script.len() + block.len() > MAX_DUMP_BYTES {
                return Err("Combined SQL schema exceeds 2 MiB".to_owned());
            }
            script.push_str(block);
        }
        Ok(())
    })?;
    Ok((prepare_mysql_export(&script)?, Some(hash)))
}

/// Publish only a fully imported, closed SQLite database. Never open the destination
/// with SQLite or replace a file another process created during the import.
pub fn import_sql(dump: &Path, dest: &Path) -> Result<(), String> {
    require_unused(dest)?;
    let mut file = File::open(dump).map_err(|_| "Cannot open SQL export")?;
    let (statements, expected_hash) = read_schema(&mut file)?;
    let parent = dest.parent().ok_or("Expected a database file path")?;
    let stage = parent.join(format!(".am-import-{}.tmp", std::process::id()));
    require_unused(&stage)?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(&stage)
        .map_err(|_| "Cannot create staging file beside database")?;
    let result = populate(&stage, &statements, &mut file, expected_hash).and_then(|()| {
        require_unused(dest)?;
        fs::hard_link(&stage, dest).map_err(|_| {
            "Cannot publish database. Choose an unused filename on a filesystem supporting hard links".to_owned()
        })
    });
    if fs::remove_file(&stage).is_err() {
        eprintln!(
            "Warning: could not remove private import staging file {}",
            stage.display()
        );
    }
    result
}

fn populate(
    path: &Path,
    statements: &[String],
    file: &mut File,
    expected_hash: Option<blake3::Hash>,
) -> Result<(), String> {
    let mut conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|_| "Cannot open staged SQLite database")?;
    // Exports may order child tables before parents. Check all references after loading.
    conn.execute_batch("PRAGMA foreign_keys = OFF; PRAGMA trusted_schema = OFF;")
        .map_err(|_| "Cannot configure import database")?;
    let tx = conn.transaction().map_err(|_| "Cannot start SQL import")?;
    let mut index = 0usize;
    let mut execute = |statement: &str| -> Result<(), String> {
        // SQL and SQLite error strings may contain personal data from the dump.
        let invalid = || format!("Unsupported SQL at converted statement {}", index + 1);
        let translated = translate_mysql(statement, &MySqlParams::None).map_err(|_| invalid())?;
        if !matches!(translated.verb, MySqlVerb::CreateTable | MySqlVerb::Insert)
            || !translated.params.is_empty()
            || translated.main_table.is_none()
        {
            return Err(invalid());
        }
        validate_resource_sql(MYSQL_SHARED_RESOURCE, &translated.sql, 0, false)
            .map_err(|_| invalid())?;
        tx.execute(&translated.sql, []).map_err(|_| {
            format!("SQL import failed at converted statement {}. Check schema, values and duplicate keys", index + 1)
        })?;
        index += 1;
        Ok(())
    };
    for statement in statements {
        execute(statement)?;
    }
    if let Some(expected) = expected_hash {
        let actual = scan_export(file, |kind, block| {
            if kind == ExportBlock::Rows {
                for statement in prepare_mysql_export(block)? {
                    execute(&statement)?;
                }
            }
            Ok(())
        })?;
        if actual != expected {
            return Err("SQL export changed during import".to_owned());
        }
    }
    // foreign_key_check examines rows, so an empty child can otherwise
    // be published without the table required for its first insert.
    let missing_parent: bool = tx
        .query_row(
            r#"SELECT EXISTS (
                   SELECT 1 FROM sqlite_schema AS child
                   JOIN pragma_foreign_key_list(child.name) AS fk
                   WHERE child.type = 'table' AND NOT EXISTS (
                       SELECT 1 FROM sqlite_schema AS parent
                       WHERE parent.type = 'table' AND parent.name = fk."table" COLLATE NOCASE
                   )
               )"#,
            [],
            |row| row.get(0),
        )
        .map_err(|_| "Cannot check imported table dependencies")?;
    if missing_parent {
        return Err("SQL export has a missing parent table. Include its schema in the same export".to_owned());
    }
    let violations: i64 = tx
        .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })
        .map_err(|_| "Cannot verify imported foreign keys")?;
    if violations != 0 {
        return Err("SQL export has unresolved foreign keys".to_owned());
    }
    tx.commit().map_err(|_| "Cannot commit SQL import")?;
    conn.close()
        .map_err(|_| "Cannot close imported database".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use std::fs;

    fn fixture(name: &str, check: impl FnOnce(&Path, &Path)) {
        let dir = std::env::temp_dir().join(format!("am-sql-{name}-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let dump = dir.join("export.sql");
        let dest = dir.join("americasm.db");
        check(&dump, &dest);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn imports_export_into_shared_resource_tables_without_overwriting() {
        fixture("users", |dump, dest| {
            let export = "\u{feff}/*!40101 SET NAMES utf8mb4 */; START TRANSACTION;
                DROP TABLE IF EXISTS users;
                CREATE TABLE users (id INT NOT NULL, name VARCHAR(60), accounts LONGTEXT);
                INSERT INTO users VALUES (1, 'Sam; Lee', '{\"cash\":12}'), (2, 'O''Neil', NULL);
                ALTER TABLE users ADD PRIMARY KEY (id);
                COMMIT;";
            fs::write(dump, export).unwrap();
            import_sql(dump, dest).unwrap();
            assert_eq!(fs::read_to_string(dump).unwrap(), export);
            let original = fs::read(dest).unwrap();
            fs::write(dump, "CREATE TABLE items (id INT);").unwrap();
            assert!(import_sql(dump, dest).is_err());
            assert_eq!(fs::read(dest).unwrap(), original);
            let conn = Connection::open(dest).unwrap();
            let rows = conn
                .prepare("SELECT name, accounts FROM res_mysql__users ORDER BY id")
                .unwrap()
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert_eq!(
                rows,
                [
                    ("Sam; Lee".into(), Some("{\"cash\":12}".into())),
                    ("O'Neil".into(), None)
                ]
            );
        });
    }

    #[test]
    fn refuses_leftover_sqlite_files_beside_a_missing_destination() {
        fixture("sidecars", |dump, dest| {
            fs::write(dump, "CREATE TABLE items (id INT);").unwrap();
            let wal = dest.with_file_name("americasm.db-wal");
            fs::write(&wal, b"preserve").unwrap();
            assert!(import_sql(dump, dest).is_err());
            assert!(!dest.exists());
            assert_eq!(fs::read(wal).unwrap(), b"preserve");
        });
    }

    #[test]
    fn refuses_implicit_row_loss_and_inconsistent_exports() {
        fixture("integrity", |dump, dest| {
            for export in [
                "CREATE TABLE t (id INT UNIQUE ON CONFLICT IGNORE); INSERT INTO t VALUES (1), (1);",
                "CREATE TABLE t (id INT); /*!50003 INSERT INTO t VALUES (1) */;",
                "CREATE TABLE t (id INT); CREATE TABLE res_mysql__t (id INT);",
                "CREATE TABLE t (id INT PRIMARY KEY); CREATE TABLE c (id INT REFERENCES t(id));
                 INSERT INTO c VALUES (3);",
            ] {
                fs::write(dump, export).unwrap();
                assert!(import_sql(dump, dest).is_err(), "{export}");
                assert!(!dest.exists());
            }
        });
    }

    #[test]
    fn empty_child_needs_its_parent_even_without_rows_to_check() {
        fixture("missing-parent", |dump, dest| {
            let child = "CREATE TABLE financing (id INT REFERENCES cars(id) ON UPDATE CASCADE);";
            fs::write(dump, child).unwrap();
            let error = import_sql(dump, dest).unwrap_err();
            assert!(error.contains("missing parent table"), "{error}");
            assert!(!dest.exists());

            // Child first is valid when the parent appears later in the same dump.
            fs::write(dump, format!("{child} CREATE TABLE Cars (id INT PRIMARY KEY);")).unwrap();
            import_sql(dump, dest).unwrap();
        });
    }

    #[test]
    fn database_text_defaults_do_not_block_esx_tables() {
        fixture("esx-db", |dump, dest| {
            let sql = "CREATE DATABASE IF NOT EXISTS es_extended;
                       ALTER DATABASE es_extended DEFAULT CHARACTER SET UTF8MB4;
                       ALTER DATABASE es_extended DEFAULT COLLATE UTF8MB4_UNICODE_CI;
                       USE es_extended;
                       CREATE TABLE jobs (name VARCHAR(30) PRIMARY KEY);
                       INSERT INTO jobs VALUES ('unemployed');";
            fs::write(dump, sql).unwrap();
            import_sql(dump, dest).unwrap();
            let conn = Connection::open(dest).unwrap();
            let name: String = conn
                .query_row("SELECT name FROM res_mysql__jobs", [], |r| r.get(0))
                .unwrap();
            assert_eq!(name, "unemployed");
            for invalid in [
                sql.replace("USE es_extended", "USE other"),
                sql.replace("ALTER DATABASE es_extended", "ALTER DATABASE other"),
                format!("{sql} USE es_extended;"),
                format!("CREATE DATABASE other; {sql}"),
            ] {
                assert!(prepare_mysql_export(&invalid).is_err());
            }
            for other in ["READ ONLY = 1", "DEFAULT COLLATE utf8mb4_bin EXTRA"] {
                let script = format!("{sql} ALTER DATABASE es_extended {other};");
                assert!(prepare_mysql_export(&script).is_err());
            }
        });
    }

    #[test]
    fn named_foreign_key_index_preserves_both_cascades() {
        fixture("qbx-finance", |dump, dest| {
            let sql = "CREATE TABLE vehicles (id INT NOT NULL, PRIMARY KEY (id));
                       CREATE TABLE financing (vehicleId INT NOT NULL, PRIMARY KEY (vehicleId),
                          FOREIGN KEY `vehicleId` (vehicleId) REFERENCES vehicles (id)
                          ON DELETE CASCADE ON UPDATE CASCADE);
                       INSERT INTO vehicles VALUES (17);
                       INSERT INTO financing VALUES (17);";
            fs::write(dump, sql).unwrap();
            import_sql(dump, dest).unwrap();
            let conn = Connection::open(dest).unwrap();
            conn.execute_batch("PRAGMA foreign_keys=ON; UPDATE res_mysql__vehicles SET id=18;")
                .unwrap();
            let id: i64 = conn
                .query_row("SELECT vehicleId FROM res_mysql__financing", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(id, 18);
            conn.execute("DELETE FROM res_mysql__vehicles WHERE id=18", [])
                .unwrap();
            let count: i64 = conn
                .query_row("SELECT COUNT(*) FROM res_mysql__financing", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(count, 0);
        });
    }

    #[test]
    fn added_columns_precede_existing_table_constraints() {
        fixture("esx-add", |dump, dest| {
            fs::write(
                dump,
                "CREATE TABLE users (id INT NOT NULL, PRIMARY KEY (id));
                 ALTER TABLE users ADD COLUMN pincode INT NULL;
                 INSERT INTO users VALUES (1, 5678);",
            )
            .unwrap();
            import_sql(dump, dest).unwrap();
            let conn = Connection::open(dest).unwrap();
            let pin: i64 = conn
                .query_row("SELECT pincode FROM res_mysql__users WHERE id=1", [], |r| r.get(0))
                .unwrap();
            assert_eq!(pin, 5678);
        });
    }

    #[test]
    fn added_columns_preserve_mysql_positions_for_unnamed_values() {
        fixture("qbx-add", |dump, dest| {
            fs::write(
                dump,
                "CREATE TABLE players(id INT, name TEXT, last_updated INT, PRIMARY KEY(id));
                 ALTER TABLE players ADD COLUMN IF NOT EXISTS last_logged_out INT AFTER last_updated,
                     ADD COLUMN userId INT AFTER id;
                 ALTER TABLE players ADD COLUMN IF NOT EXISTS userid INT AFTER id;
                 ALTER TABLE players ADD COLUMN season INT FIRST;
                 INSERT INTO players VALUES (9,1,7,'test',10,11);",
            )
            .unwrap();
            import_sql(dump, dest).unwrap();
            let conn = Connection::open(dest).unwrap();
            let matches: i64 = conn
                .query_row(
                    "SELECT count(*) FROM res_mysql__players WHERE season=9 AND id=1
                     AND userId=7 AND name='test' AND last_updated=10 AND last_logged_out=11",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(matches, 1);
        });
    }

    #[test]
    fn added_columns_reject_unknown_positions_and_unconditional_duplicates() {
        fixture("bad-add", |dump, dest| {
            for def in ["name TEXT AFTER missing", "ID INT"] {
                let script = format!("CREATE TABLE users (id INT); ALTER TABLE users ADD {def};");
                fs::write(dump, script).unwrap();
                assert!(import_sql(dump, dest).is_err());
                assert!(!dest.exists());
            }
        });
    }

    #[test]
    fn large_export_never_reorders_rows_ahead_of_their_table() {
        fixture("early-row", |dump, dest| {
            let tail = "INSERT INTO users VALUES (2);\n".repeat(4100);
            for drop in ["", "DROP TABLE IF EXISTS users;\n"] {
                let script = format!(
                    "INSERT INTO users VALUES (1);\n{drop}CREATE TABLE users (id INT);\n{tail}"
                );
                fs::write(dump, script).unwrap();
                assert!(import_sql(dump, dest).is_err());
                assert!(!dest.exists());
            }
        });
    }

    #[test]
    fn large_export_recognizes_comments_after_row_batches() {
        fixture("row-comments", |dump, dest| {
            let mut export = "CREATE TABLE t (id INT);\n".to_string();
            for id in 1..=4100 {
                export.push_str(&format!("INSERT INTO t VALUES ({id}); -- imported row\n"));
            }
            export.push_str("ALTER TABLE t ADD PRIMARY KEY (id);\n");
            fs::write(dump, export).unwrap();
            import_sql(dump, dest).unwrap();
            let db = Connection::open(dest).unwrap();
            let count: i64 = db
                .query_row("SELECT COUNT(*) FROM res_mysql__t", [], |row| row.get(0))
                .unwrap();
            assert_eq!(count, 4100);
        });
    }

    #[test]
    fn many_small_insert_lines_use_the_same_bounded_path() {
        fixture("many", |dump, dest| {
            let mut export = String::from("CREATE TABLE t (id INT);\n");
            for i in 0..4100 {
                export.push_str(&format!("INSERT INTO t VALUES ({i});\n"));
            }
            assert!(export.len() < MAX_DUMP_BYTES);
            fs::write(dump, export).unwrap();
            import_sql(dump, dest).unwrap();
            let db = Connection::open(dest).unwrap();
            let count: i64 = db
                .query_row("SELECT COUNT(*) FROM res_mysql__t", [], |row| row.get(0))
                .unwrap();
            assert_eq!(count, 4100);
        });
    }

    #[test]
    fn large_export_rejects_changes_between_passes() {
        fixture("changes", |dump, dest| {
            let rows = "INSERT INTO users VALUES (42);\n";
            let mut export = "CREATE TABLE users (id INT);\n".to_string();
            export.push_str(&rows.repeat(2));
            fs::write(dump, &export).unwrap();
            let mut file = File::open(dump).unwrap();
            let expected = scan_export(&mut file, |_, _| Ok(())).unwrap();
            fs::write(dump, export.replace("42", "43")).unwrap();
            File::create(dest).unwrap();
            let schema = prepare_mysql_export("CREATE TABLE users (id INT);").unwrap();
            let error = populate(dest, &schema, &mut file, Some(expected)).unwrap_err();
            assert!(error.contains("changed during import"));
            let db = Connection::open(dest).unwrap();
            let tables: i64 = db
                .query_row("SELECT COUNT(*) FROM sqlite_schema", [], |row| row.get(0))
                .unwrap();
            assert_eq!(tables, 0);
        });
    }

    #[test]
    fn large_export_preserves_rows_and_late_keys_and_rolls_back_bad_tail() {
        fixture("large", |dump, dest| {
            let mut export = String::from("CREATE TABLE users (id INT, name TEXT);\r\n");
            let name = "Å;".repeat(165);
            for id in 1..=4500 {
                export.push_str(&format!("INSERT INTO users VALUES ({id}, '{name}');\r\n"));
            }
            export.push_str("ALTER TABLE users ADD PRIMARY KEY (id);\n");
            assert!(export.len() > MAX_DUMP_BYTES);
            fs::write(
                dump,
                format!("{export}INSERT INTO users VALUES (4500, 'private_value');\n"),
            )
            .unwrap();
            let error = import_sql(dump, dest).unwrap_err();
            assert!(!error.contains("private_value"));
            assert!(!dest.exists());
            assert_eq!(fs::read_dir(dump.parent().unwrap()).unwrap().count(), 1);
            fs::write(dump, &export).unwrap();
            import_sql(dump, dest).unwrap();
            let db = Connection::open(dest).unwrap();
            let rows: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM res_mysql__users WHERE name = ?1",
                    [&name],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(rows, 4500);
        });
    }

    #[test]
    fn refuses_unsupported_or_conflicting_rows_without_publishing_or_logging_data() {
        fixture("failure", |dump, dest| {
            for tail in [
                "CREATE VIEW private_value AS SELECT * FROM users;",
                "INSERT INTO users VALUES (1, 'private_value');",
                "INSERT INTO users VALUES (2, 'ok'), (1, 'private_value');",
                "INSERT INTO missing VALUES ('private_value');",
                "REPLACE INTO users VALUES (1, 'private_value');",
                "UPDATE users SET name = 'private_value';",
                "DELETE FROM users;",
                "INSERT INTO users SELECT 2, 'private_value';",
                "INSERT INTO users VALUES (2, 'private_value);",
            ] {
                let export = format!(
                    "CREATE TABLE users (id INT PRIMARY KEY, name TEXT);
                    INSERT INTO users VALUES (1, 'private_value'); {tail}"
                );
                fs::write(dump, export).unwrap();
                let error = import_sql(dump, dest).unwrap_err();
                assert!(!error.contains("private_value"));
                assert!(!dest.exists());
                assert_eq!(fs::read_dir(dump.parent().unwrap()).unwrap().count(), 1);
            }
        });
    }
}

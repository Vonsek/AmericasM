//! Offline import of an operator-supplied MySQL export into the oxmysql namespace.
//! The server creates its unrelated core tables during normal first-start migrations.

use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::Path;

use americasm_scripting::mysql_compat::{
    MAX_DUMP_BYTES, MYSQL_SHARED_RESOURCE, MySqlParams, MySqlVerb, prepare_mysql_export,
    translate_mysql,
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

/// Publish only a fully imported, closed SQLite database. Never open the destination
/// with SQLite or replace a file another process created during the import.
pub fn import_sql(dump: &Path, dest: &Path) -> Result<(), String> {
    require_unused(dest)?;
    let mut script = String::new();
    File::open(dump)
        .map_err(|_| "Cannot open SQL export")?
        .take(MAX_DUMP_BYTES as u64 + 1)
        .read_to_string(&mut script)
        .map_err(|_| "Cannot read SQL export as UTF-8")?;
    let statements = prepare_mysql_export(&script)?;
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
    let result = populate(&stage, &statements).and_then(|()| {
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

fn populate(path: &Path, statements: &[String]) -> Result<(), String> {
    let mut conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|_| "Cannot open staged SQLite database")?;
    // Exports may order child tables before parents. Check all references after loading.
    conn.execute_batch("PRAGMA foreign_keys = OFF; PRAGMA trusted_schema = OFF;")
        .map_err(|_| "Cannot configure import database")?;
    let tx = conn.transaction().map_err(|_| "Cannot start SQL import")?;
    for (index, statement) in statements.iter().enumerate() {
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

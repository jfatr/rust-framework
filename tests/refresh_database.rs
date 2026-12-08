use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use laravel::Application;
use laravel::config::Env;
use laravel::db::{Connection, DatabaseManager, Migrations};
use laravel::event::Event;
use laravel::foundation::StartupError;
use laravel::model::{Created, create, model};

use crate::migrations::{audits, users};
use crate::support::TempDir;

fn application(url: &str, migrations: Migrations) -> Application {
    configure(url).with_migrations(migrations).refresh_database().create()
}

fn configure(url: &str) -> laravel::foundation::ApplicationBuilder {
    Application::configure().replace_env(Env::from_iter([
        ("APP_ENV", "testing"),
        ("DB_CONNECTION", "primary"),
        ("DATABASE_URL", url),
    ]))
}

/// Run one test's worth of work on a runtime of its own, as `#[laravel::test]` does. The test's
/// connections close when its runtime ends, which gives its database back. Two tests that share a
/// database wait for each other, so the work has a time limit.
fn test<T>(work: impl AsyncFnOnce() -> laravel::Result<T>) -> laravel::Result<T> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async { tokio::time::timeout(Duration::from_secs(30), work()).await })
        .expect("the test shouldn't wait for another")
}

async fn database(app: &Application) -> laravel::Result<Connection> {
    app.resolve::<DatabaseManager>().await.default_connection()
}

async fn count(app: &Application, sql: &'static str) -> laravel::Result<i64> {
    Ok(database(app).await?.query(sql).scalar::<i64>().await?.unwrap_or(0))
}

fn sqlite(root: &TempDir) -> String {
    format!("sqlite://{}", root.join("database.sqlite").display())
}

fn files(root: &TempDir) -> Vec<String> {
    let mut files: Vec<_> = std::fs::read_dir(&**root)
        .expect("the directory should be readable")
        .map(|entry| {
            entry
                .expect("the entry should be readable")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.ends_with(".sqlite"))
        .collect();
    files.sort();
    files
}

#[test]
fn tests_that_run_one_after_another_reuse_one_migrated_database() -> laravel::Result<()> {
    let root = TempDir::new("refresh-sequential");
    let url = sqlite(&root);

    for _ in 0..2 {
        test(async || {
            let app = application(&url, users());
            assert_eq!(count(&app, "SELECT COUNT(*) FROM users").await?, 0);
            database(&app)
                .await?
                .query("INSERT INTO users (email) VALUES ('taylor@laravel.com')")
                .insert()
                .await?;
            assert_eq!(count(&app, "SELECT COUNT(*) FROM users").await?, 1);
            assert_eq!(count(&app, "SELECT COUNT(*) FROM migrations").await?, 2);
            Ok(())
        })?;
    }

    // This crate's tests compile with `cfg(test)`, so they get the copies for unit tests...
    assert_eq!(files(&root), ["database_unit_1.sqlite"]);
    Ok(())
}

#[test]
fn tests_that_run_at_the_same_time_get_databases_of_their_own() -> laravel::Result<()> {
    let root = TempDir::new("refresh-concurrent");
    let url = sqlite(&root);

    test(async || {
        let first = application(&url, users());
        let second = application(&url, users());
        let insert = "INSERT INTO users (email) VALUES ('taylor@laravel.com')";

        // The first test's transaction holds its database's write lock until the test ends...
        database(&first).await?.query(insert).insert().await?;
        tokio::time::timeout(Duration::from_secs(1), database(&second).await?.query(insert).insert())
            .await
            .expect("the second test shouldn't wait for the first")?;

        assert_eq!(count(&first, "SELECT COUNT(*) FROM users").await?, 1);
        assert_eq!(count(&second, "SELECT COUNT(*) FROM users").await?, 1);
        Ok(())
    })?;

    assert_eq!(files(&root), ["database_unit_1.sqlite", "database_unit_2.sqlite"]);
    Ok(())
}

#[test]
fn a_database_that_a_test_committed_to_is_rebuilt_for_the_next_test() -> laravel::Result<()> {
    let root = TempDir::new("refresh-committed");
    let url = sqlite(&root);

    test(async || {
        let app = application(&url, users());
        let connection = database(&app).await?;
        connection
            .query("INSERT INTO users (email) VALUES ('taylor@laravel.com')")
            .insert()
            .await?;
        // As a DDL statement on MySQL does, commit the test's transaction behind its back...
        connection.query("COMMIT").unprepared().await?;
        Ok(())
    })?;

    test(async || {
        let app = application(&url, users());
        assert_eq!(count(&app, "SELECT COUNT(*) FROM users").await?, 0);
        Ok(())
    })
}

#[test]
fn a_new_build_of_the_migrations_rebuilds_the_database() -> laravel::Result<()> {
    let root = TempDir::new("refresh-changed");
    let url = sqlite(&root);
    let tables = "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name IN ('users', 'audits')";

    test(async || {
        let app = application(&url, users());
        assert_eq!(count(&app, tables).await?, 1);
        Ok(())
    })?;

    test(async || {
        let app = application(&url, audits());
        assert_eq!(count(&app, tables).await?, 1);
        assert_eq!(count(&app, "SELECT COUNT(*) FROM audits").await?, 0);
        Ok(())
    })
}

#[tokio::test]
async fn application_transactions_commit_into_the_tests_transaction_and_run_after_commit_callbacks()
-> laravel::Result<()> {
    let root = TempDir::new("refresh-transactions");
    let app = application(&sqlite(&root), users());
    let connection = database(&app).await?;
    let committed = Arc::new(AtomicBool::new(false));

    let flag = Arc::clone(&committed);
    connection
        .transaction(async |tx| {
            assert_eq!(tx.level(), 1);
            tx.query("INSERT INTO users (email) VALUES ('a@laravel.com')")
                .insert()
                .await?;
            tx.after_commit(move || async move {
                flag.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await
        })
        .await?;
    assert!(committed.load(Ordering::SeqCst));

    let failed = connection
        .transaction(async |tx| {
            tx.query("INSERT INTO users (email) VALUES ('b@laravel.com')")
                .insert()
                .await?;
            Err::<(), _>(laravel::abort_with(500, "rolled back"))
        })
        .await;
    assert!(failed.is_err());
    assert_eq!(count(&app, "SELECT COUNT(*) FROM users").await?, 1);
    Ok(())
}

#[model]
pub struct User {
    pub id: i64,
    pub email: String,
}

#[tokio::test]
async fn model_listeners_run_in_the_tests_transaction_and_wait_for_the_applications_commit() -> laravel::Result<()> {
    let root = TempDir::new("refresh-events");
    let welcomed = Arc::new(Mutex::new(Vec::new()));
    let app = configure(&sqlite(&root))
        .with_migrations(users())
        .refresh_database()
        .with_events({
            let welcomed = Arc::clone(&welcomed);
            move |events, _| {
                events.listen(move |event: Event<Created<User>>| {
                    let welcomed = Arc::clone(&welcomed);
                    async move { welcomed.lock().unwrap().push(event.model.email.clone()) }
                });
            }
        })
        .create();

    app.scope(async || {
        create!(User {
            email: "taylor@laravel.com"
        })
        .await?;
        assert_eq!(*welcomed.lock().unwrap(), ["taylor@laravel.com"]);

        laravel::db::transaction(async |_| {
            create!(User {
                email: "abigail@laravel.com"
            })
            .await?;
            assert_eq!(*welcomed.lock().unwrap(), ["taylor@laravel.com"]);
            Ok(())
        })
        .await?;
        assert_eq!(*welcomed.lock().unwrap(), ["taylor@laravel.com", "abigail@laravel.com"]);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn an_in_memory_database_is_migrated_for_each_test() -> laravel::Result<()> {
    for _ in 0..2 {
        let app = application("sqlite::memory:", users());
        database(&app)
            .await?
            .query("INSERT INTO users (email) VALUES ('a@laravel.com')")
            .insert()
            .await?;
        assert_eq!(count(&app, "SELECT COUNT(*) FROM users").await?, 1);
    }
    Ok(())
}

#[test]
fn refreshing_outside_the_testing_environment_stops_the_application() {
    let error = Application::configure()
        .replace_env(Env::from_iter([("APP_ENV", "local")]))
        .refresh_database()
        .try_create()
        .expect_err("refreshing outside testing should be a startup error");

    assert_eq!(error, StartupError::RefreshDatabase("local".into()));
}

/// A database name of this process's own on `url`'s server, and the server's URL without it.
#[cfg(any(feature = "database-postgres", feature = "database-mysql"))]
fn disposable(url: &str, purpose: &str) -> (String, String) {
    let (server, _) = url.rsplit_once('/').expect("the URL should name a database");
    (
        server.to_owned(),
        format!("laravel_refresh_{purpose}_{}", std::process::id()),
    )
}

/// Drop a PostgreSQL test database's slots, even while their connections close.
#[cfg(feature = "database-postgres")]
fn drop_postgres_slots(server: &str, name: &str) -> laravel::Result<()> {
    test(async || {
        let admin = configure(&format!("{server}/postgres")).create();
        for slot in [1, 2] {
            let sql = format!("DROP DATABASE IF EXISTS {name}_{slot} WITH (FORCE)");
            database(&admin)
                .await?
                .query(laravel::db::AssertSqlSafe(sql))
                .statement()
                .await?;
        }
        Ok(())
    })
}

#[cfg(feature = "database-postgres")]
#[test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
fn postgres_creates_a_database_for_each_concurrent_test_and_survives_failed_queries() -> laravel::Result<()> {
    let (server, name) = disposable(&std::env::var("LARAVEL_TEST_POSTGRES_URL")?, "concurrent");
    let url = format!("{server}/{name}");
    let unique = "CREATE UNIQUE INDEX users_email_unique ON users (email)";
    let insert = "INSERT INTO users (email) VALUES ('taylor@laravel.com')";

    let ran = test(async || {
        let first = application(&url, users());
        let second = application(&url, users());
        for app in [&first, &second] {
            database(app).await?.query(unique).statement().await?;
        }

        database(&first).await?.query(insert).insert().await?;
        // In a shared database, the second insert would wait for the first test's transaction...
        tokio::time::timeout(Duration::from_secs(1), database(&second).await?.query(insert).insert())
            .await
            .expect("the second test shouldn't wait for the first")?;
        assert!(database(&first).await?.query(insert).insert().await.is_err());
        assert_eq!(count(&first, "SELECT COUNT(*) FROM users").await?, 1);
        Ok(())
    })
    .and_then(|()| {
        test(async || {
            let app = application(&url, users());
            assert_eq!(count(&app, "SELECT COUNT(*) FROM users").await?, 0);
            Ok(())
        })
    });

    drop_postgres_slots(&server, &name)?;
    ran
}

#[cfg(feature = "database-postgres")]
laravel::db::migrations!(fn cache = "tests/fixtures/migrations/cache");

#[cfg(feature = "database-postgres")]
#[test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
fn postgres_cache_and_its_locks_work_inside_an_application_transaction() -> laravel::Result<()> {
    let (server, name) = disposable(&std::env::var("LARAVEL_TEST_POSTGRES_URL")?, "stores");
    let mut migrations = users();
    migrations.add(cache());

    let ran = test(async || {
        let app = configure(&format!("{server}/{name}"))
            .with_env("CACHE_STORE", "database")
            .with_migrations(migrations)
            .refresh_database()
            .create();
        app.scope(async || {
            database(&app)
                .await?
                .transaction(async |tx| {
                    tx.query("INSERT INTO users (email) VALUES ('taylor@laravel.com')")
                        .insert()
                        .await?;
                    laravel::cache::put("greeting", "Hello", Duration::from_secs(60)).await?;
                    // Locks run outside the application's transaction, as they do outside tests, so...
                    // they need a connection the transaction isn't holding...
                    let lock = laravel::cache::lock("reports", Duration::from_secs(60))?;
                    let acquired = tokio::time::timeout(Duration::from_secs(2), lock.acquire())
                        .await
                        .expect("the lock shouldn't wait for the transaction")?;
                    assert!(acquired);
                    Ok(())
                })
                .await?;
            assert_eq!(
                laravel::cache::get::<String>("greeting").await?.as_deref(),
                Some("Hello")
            );
            Ok(())
        })
        .await
    });

    drop_postgres_slots(&server, &name)?;
    ran
}

#[cfg(feature = "database-mysql")]
#[test]
#[ignore = "requires LARAVEL_TEST_MYSQL_URL pointing to a disposable database"]
fn mysql_rebuilds_a_database_after_ddl_commits_a_tests_transaction() -> laravel::Result<()> {
    let url = std::env::var("LARAVEL_TEST_MYSQL_URL")?;
    let (server, name) = disposable(&url, "ddl");
    let configured = format!("{server}/{name}");

    let ran = test(async || {
        let app = application(&configured, users());
        let connection = database(&app).await?;
        connection
            .query("INSERT INTO users (id, email) VALUES (1, 'taylor@laravel.com')")
            .insert()
            .await?;
        connection.query("CREATE TABLE leftovers (id INT)").statement().await?;
        Ok(())
    })
    .and_then(|()| {
        test(async || {
            let app = application(&configured, users());
            assert_eq!(count(&app, "SELECT COUNT(*) FROM users").await?, 0);
            let leftovers = "SELECT COUNT(*) FROM information_schema.tables \
                             WHERE table_schema = DATABASE() AND table_name = 'leftovers'";
            assert_eq!(count(&app, leftovers).await?, 0);
            Ok(())
        })
    });

    test(async || {
        let admin = configure(&url).create();
        for number in [1, 2] {
            let sql = format!("DROP DATABASE IF EXISTS `{name}_{number}`");
            database(&admin)
                .await?
                .query(laravel::db::AssertSqlSafe(sql))
                .statement()
                .await?;
        }
        Ok(())
    })?;
    ran
}

#[test]
fn on_sqlite_writes_outside_the_transaction_join_the_tests_transaction() -> laravel::Result<()> {
    let root = TempDir::new("refresh-outside");
    let url = sqlite(&root);

    test(async || {
        let app = application(&url, users());
        let outside = database(&app).await?.outside_transaction();
        // SQLite allows one writer, and the test's transaction is already writing...
        tokio::time::timeout(
            Duration::from_secs(2),
            outside
                .query("INSERT INTO users (email) VALUES ('taylor@laravel.com')")
                .insert(),
        )
        .await
        .expect("the write shouldn't wait for the test's transaction")?;
        assert_eq!(count(&app, "SELECT COUNT(*) FROM users").await?, 1);
        Ok(())
    })?;

    test(async || {
        let app = application(&url, users());
        assert_eq!(count(&app, "SELECT COUNT(*) FROM users").await?, 0);
        Ok(())
    })
}

#[test]
fn a_tests_transaction_waits_for_the_previous_tests_write_to_its_database() -> laravel::Result<()> {
    let root = TempDir::new("refresh-immediate");
    let url = format!("{}?busy_timeout=5000", sqlite(&root));
    test(async || {
        database(&application(&url, users())).await?;
        Ok(())
    })?;
    assert_eq!(files(&root), ["database_unit_1.sqlite"]);

    // The previous test's connection hasn't rolled back its claim yet, and holds the write lock...
    let slot = format!("sqlite://{}", root.join("database_unit_1.sqlite").display());
    let (claimed, wait_for_claim) = std::sync::mpsc::channel();
    let previous = std::thread::spawn(move || {
        test(async || {
            let manager = DatabaseManager::new(&laravel::config::database::Database::default(), "/tmp");
            let connection = manager.connect(laravel::config::database::ConnectionConfig::new(slot))?;
            let mut tx = connection.begin().await?;
            tx.query("DELETE FROM refreshed_database").delete().await?;
            claimed.send(()).expect("the next test should be waiting");
            tokio::time::sleep(Duration::from_millis(300)).await;
            tx.rollback().await?;
            Ok(())
        })
    });
    wait_for_claim
        .recv()
        .expect("the previous test should claim its database");

    // ...so the next test's claim, a read then a write, waits for it instead of failing at once.
    test(async || {
        let app = application(&url, users());
        assert_eq!(count(&app, "SELECT COUNT(*) FROM users").await?, 0);
        Ok(())
    })?;
    previous.join().expect("the previous test shouldn't panic")
}

#[test]
fn tests_that_only_read_another_sqlite_connection_in_immediate_mode_run_at_the_same_time() -> laravel::Result<()> {
    let root = TempDir::new("refresh-immediate-reporting");
    let url = sqlite(&root);
    let reporting = format!(
        "sqlite://{}?mode=rwc&transaction_mode=immediate&busy_timeout=200",
        root.join("reporting.sqlite").display()
    );
    let app = |url: &str, reporting: &str| {
        let reporting = reporting.to_owned();
        configure(url)
            .with_config(move |config, _| {
                config.database.connections.insert(
                    "reporting".into(),
                    laravel::config::database::ConnectionConfig::new(reporting),
                );
            })
            .with_migrations(users())
            .refresh_database()
            .create()
    };
    let read = async |app: &Application| -> laravel::Result<i64> {
        let manager = app.resolve::<DatabaseManager>().await;
        Ok(manager
            .connection("reporting")?
            .query("SELECT 1")
            .scalar::<i64>()
            .await?
            .unwrap_or(0))
    };

    // One test reads the other connection and keeps running...
    let (read_once, wait_for_read) = std::sync::mpsc::channel();
    let first = {
        let (url, reporting) = (url.clone(), reporting.clone());
        std::thread::spawn(move || {
            test(async || {
                let app = app(&url, &reporting);
                assert_eq!(read(&app).await?, 1);
                read_once.send(()).expect("the second test should be waiting");
                tokio::time::sleep(Duration::from_millis(800)).await;
                Ok(())
            })
        })
    };
    wait_for_read.recv().expect("the first test should read");

    // ...while another test only reads it too, which shouldn't wait for the first test to end.
    test(async || {
        let app = app(&url, &reporting);
        assert_eq!(read(&app).await?, 1);
        Ok(())
    })?;
    first.join().expect("the first test shouldn't panic")
}

#[test]
fn an_immediate_test_transaction_that_times_out_on_the_lock_does_not_rebuild_its_database() -> laravel::Result<()> {
    let root = TempDir::new("refresh-immediate-timeout");
    let url = format!("{}?transaction_mode=immediate&busy_timeout=200", sqlite(&root));
    test(async || {
        database(&application(&url, users())).await?;
        Ok(())
    })?;
    assert_eq!(files(&root), ["database_unit_1.sqlite"]);

    // A table the migrations don't create shows whether the next test rebuilt the database...
    let slot = format!("sqlite://{}", root.join("database_unit_1.sqlite").display());
    test(async || {
        let manager = DatabaseManager::new(&laravel::config::database::Database::default(), "/tmp");
        let connection = manager.connect(laravel::config::database::ConnectionConfig::new(slot.clone()))?;
        connection.query("CREATE TABLE kept (id INTEGER)").statement().await?;
        Ok(())
    })?;

    // ...when the previous test's connection holds the write lock past the busy timeout.
    let (claimed, wait_for_claim) = std::sync::mpsc::channel();
    let (release, wait_for_release) = std::sync::mpsc::channel::<()>();
    let previous = {
        let slot = slot.clone();
        std::thread::spawn(move || {
            test(async || {
                let manager = DatabaseManager::new(&laravel::config::database::Database::default(), "/tmp");
                let connection = manager.connect(laravel::config::database::ConnectionConfig::new(slot))?;
                let mut tx = connection.begin().await?;
                tx.query("DELETE FROM refreshed_database").delete().await?;
                claimed.send(()).expect("the next test should be waiting");
                // Hold the lock until the next test has given up on it.
                let _ = wait_for_release.recv();
                tx.rollback().await?;
                Ok(())
            })
        })
    };
    wait_for_claim
        .recv()
        .expect("the previous test should claim its database");

    // The next test fails as it claims the database, on the lock, and doesn't try to rebuild it.
    let error = test(async || {
        let app = application(&url, users());
        Ok(app
            .boot()
            .await
            .expect_err("the next test shouldn't claim a database another connection holds"))
    })?;
    drop(release);
    assert!(
        format!("{error:#}").contains("couldn't acquire a connection to database `primary`"),
        "the claim should fail as it acquires the test's connection: {error:#}"
    );
    assert!(
        error.chain().any(|cause| cause
            .downcast_ref::<laravel::db::DatabaseError>()
            .and_then(laravel::db::DatabaseError::as_server_error)
            .is_some_and(|server| server.kind == laravel::db::ErrorKind::Busy)),
        "the claim should fail on the lock: {error:#}"
    );
    previous.join().expect("the previous test shouldn't panic")?;

    test(async || {
        let manager = DatabaseManager::new(&laravel::config::database::Database::default(), "/tmp");
        let connection = manager.connect(laravel::config::database::ConnectionConfig::new(slot.clone()))?;
        let kept = connection
            .query("SELECT COUNT(*) FROM sqlite_master WHERE name = 'kept'")
            .scalar::<i64>()
            .await?;
        assert_eq!(kept, Some(1), "the lock timeout shouldn't rebuild the test's database");
        Ok(())
    })
}

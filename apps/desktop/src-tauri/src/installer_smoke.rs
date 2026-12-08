use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};
use tauri::Manager;
use truemail_core::account::{SecretStore, SystemSecretStore};
use truemail_core::crypto;

fn run(path: &Path, args: &[&str]) {
    let status = Command::new(path).args(args).status().unwrap();
    assert!(
        status.success(),
        "завершение установщика или удаления - {status}"
    );
}

fn install(installer: &Path, target: &Path, updating: bool) {
    let mut command = Command::new(installer);
    command.arg("/S");
    if updating {
        command.arg("/UPDATE");
    }
    // У NSIS последнее значение /D читается без кавычек, включая пробелы.
    let status = command
        .raw_arg(format!("/D={}", target.display()))
        .status()
        .unwrap();
    assert!(status.success(), "завершение установки - {status}");
    assert!(target.join("truemail.exe").is_file());
}

fn uninstall(target: &Path, delete_data: bool) {
    let args = if delete_data {
        vec!["/S", "/DELETEAPPDATA"]
    } else {
        vec!["/S"]
    };
    run(&target.join("uninstall.exe"), &args);
    let wait = Instant::now();
    while target.join("truemail.exe").exists() || target.join("uninstall.exe").exists() {
        assert!(
            wait.elapsed() < Duration::from_secs(60),
            "удаление не завершилось"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
#[ignore = "требуется отдельная Windows-машина GitHub Actions с собранным установщиком"]
fn windows_installer_maintains_archive_until_explicit_removal() {
    assert_eq!(std::env::var("GITHUB_ACTIONS").as_deref(), Ok("true"));
    let temporary = std::path::PathBuf::from(std::env::var_os("RUNNER_TEMP").unwrap());
    assert!(temporary.is_absolute() && temporary.is_dir());
    let installer = std::path::PathBuf::from(std::env::var_os("TRUEMAIL_TEST_INSTALLER").unwrap());
    assert!(installer.is_absolute() && installer.is_file());
    assert!(!crypto::keys_initialized().unwrap());
    assert!(crypto::load_data_dir().unwrap().is_none());

    let directory = tempfile_path(&temporary);
    let installed = directory.join("application");
    let data = directory.join("mail archive");
    std::fs::create_dir_all(&data).unwrap();
    let keep = data.join("keep.txt");
    std::fs::write(&keep, b"unrelated").unwrap();
    let profile = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap())
        .join("ru.gitverse.chernov.truemail");
    std::fs::create_dir_all(&profile).unwrap();
    let keep_profile = profile.join("keep-installer-smoke.txt");
    std::fs::write(&keep_profile, b"unrelated").unwrap();
    install(&installer, &installed, false);

    crypto::initialize_keys_from_entropy(&[19_u8; 4096]).unwrap();
    crypto::store_data_dir(&data).unwrap();
    let secret = "mail-password:installer-smoke@example.test";
    assert!(SystemSecretStore.write(secret, "sample"));
    let (blob, message_id) = tauri::async_runtime::block_on(async {
        let core = truemail_core::Core::bootstrap(data.clone()).await.unwrap();
        let blob = core.db.blobs.put(b"sample message").unwrap();
        let account: i64 = sqlx::query_scalar("INSERT INTO accounts(uuid,email,provider,backend_kind,auth_kind,secret_ref)
                     VALUES('install-smoke','installer-smoke@example.test','generic','imap','password',?) RETURNING id")
            .bind(secret).fetch_one(&core.db.write_pool).await.unwrap();
        let folder: i64 = sqlx::query_scalar("INSERT INTO folders(account_id,remote_path,display_name) VALUES(?,'INBOX','INBOX') RETURNING id")
            .bind(account).fetch_one(&core.db.write_pool).await.unwrap();
        let message_id: i64 = sqlx::query_scalar(
            "INSERT INTO messages(account_id,folder_id,uid,raw_blob_ref,body_fetched)
                     VALUES(?,?,1,?,1) RETURNING id",
        )
        .bind(account)
        .bind(folder)
        .bind(&blob)
        .fetch_one(&core.db.write_pool)
        .await
        .unwrap();
        core.db.close().await;
        (data.join("blobs").join(blob), message_id)
    });
    first_send_in_open_archive(&data, "initial");
    let backup = crypto::export_key_backup("temporary test password").unwrap();
    crypto::remove_installation_keys().unwrap();
    crypto::restore_key_backup(&backup, "temporary test password").unwrap();
    crypto::store_data_dir(&data).unwrap();
    first_send_in_open_archive(&data, "restored");
    let preserved = || {
        assert!(data.join("truemail.db").is_file());
        assert!(blob.is_file());
        assert!(crypto::keys_initialized().unwrap());
        assert_eq!(
            crypto::load_data_dir().unwrap().as_deref(),
            Some(data.as_path())
        );
        assert!(SystemSecretStore.read(secret).is_some());
        tauri::async_runtime::block_on(async {
            let core = truemail_core::Core::bootstrap(data.clone()).await.unwrap();
            assert_eq!(
                core.db.message_raw_bytes(message_id).await.unwrap(),
                b"sample message"
            );
            core.db.close().await;
        });
    };
    install(&installer, &installed, true);
    preserved();
    uninstall(&installed, false);
    preserved();
    install(&installer, &installed, false);
    preserved();
    let locked_blob = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&blob)
        .unwrap();
    tauri::async_runtime::block_on(async {
        assert!(
            truemail_core::storage::remove_installation_data(&data)
                .await
                .is_err()
        );
    });
    drop(locked_blob);
    preserved();
    uninstall(&installed, true);
    assert!(!data.join("truemail.db").exists());
    assert!(!blob.exists());
    assert!(keep.is_file());
    assert!(keep_profile.is_file());
    assert!(!crypto::keys_initialized().unwrap());
    assert!(crypto::load_data_dir().unwrap().is_none());
    assert!(SystemSecretStore.read(secret).is_none());
}

fn first_send_in_open_archive(path: &Path, name: &str) {
    use tauri::test::{mock_builder, mock_context, noop_assets};
    use truemail_core::model::{
        AuthKind, BackendKind, NewAccount, Provider, Security, ServerConfig,
    };

    let app = mock_builder()
        .manage(super::initial_app_state(path.to_path_buf(), Vec::new()))
        .build(mock_context(noop_assets()))
        .unwrap();
    tauri::async_runtime::block_on(async {
        let state = app.state::<super::commands::AppState>();
        let socket = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = socket.local_addr().unwrap().port();
        let smtp = tokio::spawn(receive_test_mail(socket));
        let core = std::sync::Arc::new(
            truemail_core::Core::bootstrap(path.to_path_buf())
                .await
                .unwrap(),
        );
        let secret = format!("mail-password:{name}@example.test");
        assert!(SystemSecretStore.write(&secret, "sample"));
        let server = ServerConfig {
            host: "127.0.0.1".into(),
            port,
            security: Security::Ssl,
            tls_insecure: true,
        };
        let account = core
            .db
            .save_account(&NewAccount {
                email: format!("{name}@example.test"),
                display_name: name.into(),
                provider: Provider::Generic,
                backend_kind: BackendKind::Imap,
                auth_kind: AuthKind::Password,
                imap: Some(server.clone()),
                smtp: Some(server),
                ews_url: None,
                jmap_url: None,
                caldav_url: None,
                carddav_url: None,
                username: None,
                secret_ref: secret,
                color: None,
            })
            .await
            .unwrap();
        core.db.set_undo_send_seconds(0).await.unwrap();
        *state.core.write().await = Some(core.clone());
        let request = serde_json::from_value(serde_json::json!({"account_id":account.id,"to":["recipient@example.test"],
        "cc":[],"bcc":[],"subject":"First in this session","body_text":"Hello","body_html":null,"attachments":[]})).unwrap();
        let queued =
            super::commands::send_message(app.handle().clone(), app.state(), request, None, None)
                .await
                .unwrap();
        let message = tokio::time::timeout(Duration::from_secs(25), smtp)
            .await
            .unwrap()
            .unwrap();
        assert!(message.contains("Subject: First in this session"));
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let kind: Option<String> =
                    sqlx::query_scalar("SELECT op_kind FROM outbox_ops WHERE id=?")
                        .bind(queued.operation_id)
                        .fetch_optional(&core.db.pool)
                        .await
                        .unwrap();
                if kind.as_deref() != Some("send") {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap();
        state
            .generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        state.send_wakeup.notify_waiters();
        tokio::time::timeout(Duration::from_secs(15), async {
            while !state.send_jobs.lock().await.is_empty() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap();
        core.db.close().await;
    });
}

async fn receive_test_mail(listener: tokio::net::TcpListener) -> String {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio_rustls::rustls::{ServerConfig, pki_types::PrivatePkcs8KeyDer};
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let tls = ServerConfig::builder_with_provider(
        tokio_rustls::rustls::crypto::aws_lc_rs::default_provider().into(),
    )
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![cert.der().clone()],
        PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
    )
    .unwrap();
    let (stream, _) = listener.accept().await.unwrap();
    let stream = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(tls))
        .accept(stream)
        .await
        .unwrap();
    let mut stream = BufReader::new(stream);
    stream
        .get_mut()
        .write_all(b"220 Test SMTP\r\n")
        .await
        .unwrap();
    let mut message = String::new();
    let mut body = false;
    loop {
        let mut line = String::new();
        assert!(stream.read_line(&mut line).await.unwrap() > 0);
        if body {
            if line == ".\r\n" {
                stream
                    .get_mut()
                    .write_all(b"250 Accepted\r\n")
                    .await
                    .unwrap();
                return message;
            }
            message.push_str(&line);
        } else {
            let reply: &[u8] = if line.starts_with("EHLO ") {
                b"250-test\r\n250 AUTH PLAIN\r\n"
            } else if line.starts_with("AUTH PLAIN") {
                b"235 Authenticated\r\n"
            } else if line == "DATA\r\n" {
                body = true;
                b"354 Continue\r\n"
            } else {
                b"250 OK\r\n"
            };
            stream.get_mut().write_all(reply).await.unwrap();
        }
    }
}

fn tempfile_path(parent: &Path) -> std::path::PathBuf {
    let name = format!("truemail-installer-{:x}", rand::random::<u128>());
    let path = parent.join(name);
    std::fs::create_dir(&path).unwrap();
    path
}

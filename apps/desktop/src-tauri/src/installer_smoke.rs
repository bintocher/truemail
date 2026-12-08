use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};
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
    install(&installer, &installed, false);

    crypto::initialize_keys_from_entropy(&[19_u8; 64]).unwrap();
    crypto::store_data_dir(&data).unwrap();
    let secret = "mail-password:installer-smoke@example.test";
    assert!(SystemSecretStore.write(secret, "sample"));
    let blob = tauri::async_runtime::block_on(async {
        let core = truemail_core::Core::bootstrap(data.clone()).await.unwrap();
        let blob = core.db.blobs.put(b"sample message").unwrap();
        sqlx::query("INSERT INTO accounts(uuid,email,provider,backend_kind,auth_kind,secret_ref)
                     VALUES('install-smoke','installer-smoke@example.test','generic','imap','password',?)")
            .bind(secret).execute(&core.db.write_pool).await.unwrap();
        core.db.close().await;
        data.join("blobs").join(blob)
    });
    let preserved = || {
        assert!(data.join("truemail.db").is_file());
        assert!(blob.is_file());
        assert!(crypto::keys_initialized().unwrap());
        assert_eq!(
            crypto::load_data_dir().unwrap().as_deref(),
            Some(data.as_path())
        );
        assert!(SystemSecretStore.read(secret).is_some());
    };
    install(&installer, &installed, true);
    preserved();
    uninstall(&installed, false);
    preserved();
    install(&installer, &installed, false);
    preserved();
    uninstall(&installed, true);
    assert!(!data.join("truemail.db").exists());
    assert!(!blob.exists());
    assert!(keep.is_file());
    assert!(!crypto::keys_initialized().unwrap());
    assert!(crypto::load_data_dir().unwrap().is_none());
    assert!(SystemSecretStore.read(secret).is_none());
}

fn tempfile_path(parent: &Path) -> std::path::PathBuf {
    use rand::Rng as _;
    let name = format!("truemail-installer-{:x}", rand::rng().random::<u128>());
    let path = parent.join(name);
    std::fs::create_dir(&path).unwrap();
    path
}

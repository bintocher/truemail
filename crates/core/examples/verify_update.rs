use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use minisign_verify::{PublicKey, Signature};
use std::{env, fs, path::PathBuf};

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let config = PathBuf::from(args.next().context("Укажите файл конфигурации Tauri")?);
    let artifacts: Vec<_> = args.map(PathBuf::from).collect();
    ensure!(
        !artifacts.is_empty(),
        "Укажите хотя бы один пакет обновления"
    );
    let config: serde_json::Value = serde_json::from_slice(&fs::read(config)?)?;
    let public = config["plugins"]["updater"]["pubkey"]
        .as_str()
        .context("В конфигурации нет открытого ключа обновлений")?;
    let public = PublicKey::decode(&String::from_utf8(STANDARD.decode(public.trim())?)?)?;

    for artifact in artifacts {
        let mut signature_path = artifact.as_os_str().to_owned();
        signature_path.push(".sig");
        let signature = fs::read_to_string(signature_path)
            .with_context(|| format!("Не найдена подпись пакета {}", artifact.display()))?;
        let signature = Signature::decode(&String::from_utf8(STANDARD.decode(signature.trim())?)?)?;
        public
            .verify(&fs::read(&artifact)?, &signature, true)
            .with_context(|| format!("Подпись пакета {} не прошла проверку", artifact.display()))?;
        println!("Подпись пакета {} проверена", artifact.display());
    }
    Ok(())
}

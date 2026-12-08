mod archive;
mod checks;
mod engine;

use anyhow::{Context, Result, ensure};
use serde_json::json;
use std::path::Path;

use checks::{capabilities, child, concurrent, crash, event, migration_probe};
use engine::Engine;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("child") => {
            let engine = Engine::parse(&args.next().context("missing engine")?)?;
            let dir = args.next().context("missing directory")?;
            let point = args.next().context("missing crash point")?;
            child(engine, Path::new(&dir), &point).await
        }
        Some("evaluate") => {
            let path = args
                .next()
                .context("missing truemail migrations directory")?;
            migration_probe(Path::new(&path)).await?;
            checks::plaintext_control().await?;
            let mut failed = 0;
            for engine in [Engine::SqlCipher, Engine::TursoWal, Engine::TursoMvcc] {
                for (name, result) in [
                    ("capabilities", capabilities(engine).await),
                    ("concurrent", concurrent(engine).await),
                    ("sql_shapes", checks::sql_shapes(engine).await),
                    ("crash", crash(engine).await),
                ] {
                    if let Err(error) = result {
                        failed += 1;
                        event(
                            json!({"check":name,"engine":engine.name(),"pass":false,"error":format!("{error:#}")}),
                        );
                    }
                }
            }
            if let Err(error) = archive::roundtrip().await {
                failed += 1;
                event(
                    json!({"check":"logical_roundtrip","pass":false,"error":format!("{error:#}")}),
                );
            }
            ensure!(failed == 0, "{failed} unexpected evaluation failures");
            Ok(())
        }
        Some("bench") => {
            let dir = tempfile::tempdir()?;
            let mut failed = 0;
            let mut engines = [Engine::SqlCipher, Engine::TursoWal, Engine::TursoMvcc];
            let order = match args.next().as_deref() {
                Some("--reverse") => {
                    engines.reverse();
                    "reverse"
                }
                None => "forward",
                _ => anyhow::bail!("usage: bench [--reverse]"),
            };
            for engine in engines {
                if let Err(error) = archive::benchmark(engine, dir.path(), order).await {
                    failed += 1;
                    event(
                        json!({"check":"latency_ms","engine":engine.name(),"pass":false,"error":format!("{error:#}")}),
                    );
                }
            }
            ensure!(failed == 0, "{failed} benchmark modes failed");
            Ok(())
        }
        _ => anyhow::bail!(
            "usage: truemail-turso-evaluation evaluate <truemail-migrations-path> | bench [--reverse]"
        ),
    }
}

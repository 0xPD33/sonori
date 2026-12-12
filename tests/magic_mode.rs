use sonori::{config::AppConfig, enhancement::MagicModeEnhancer};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

fn local_config() -> anyhow::Result<AppConfig> {
    let path = std::fs::canonicalize(std::env::var("SONORI_TEST_GGUF")?)?;
    let mut config = AppConfig::default();
    config.enhancement_config.gpu_enabled =
        std::env::var("SONORI_TEST_GPU").is_ok_and(|v| v == "1");
    config.enhancement_config.model = Some(path.display().to_string());
    Ok(config)
}

/// Run against local weights without a microphone, clipboard, or network.
#[tokio::test]
#[ignore = "requires SONORI_TEST_GGUF pointing to a local instruction model"]
async fn magic_mode() -> anyhow::Result<()> {
    let config = local_config()?;
    let active = Arc::new(AtomicBool::new(true));
    let enhancer = MagicModeEnhancer::new(&config, active.clone());
    enhancer.refresh()?;
    let input = "please close the window\n\n  the meeting starts at 10";
    let mut output = input.to_owned();
    let result = enhancer.enhance(&mut output).await;
    std::fs::write(
        "target/magic-mode.txt",
        format!("{input}\n---\n{output}\n{result:?}\n"),
    )?;
    if result.is_err() {
        assert_eq!(input, output);
    }
    result?;
    assert!(output.contains("\n\n  ") && output.contains("10"));
    active.store(false, Ordering::Release);
    enhancer.refresh()?;
    let mut disabled = input.to_owned();
    enhancer.enhance(&mut disabled).await?;
    assert_eq!(disabled, input);
    Ok(())
}

#[tokio::test]
#[ignore = "requires SONORI_TEST_GGUF pointing to a local model"]
async fn cancel_rewrite() -> anyhow::Result<()> {
    let config = local_config()?;
    let active = Arc::new(AtomicBool::new(true));
    let enhancer = Arc::new(MagicModeEnhancer::new(&config, active.clone()));
    enhancer.refresh()?;
    assert_eq!(enhancer.state(), "ready");
    let original = "Do not change the timeout of 150 ms.\n\n  Keep Cargo.toml intact.";
    let mut output = original.to_string();
    let (result, shutdown) = tokio::join!(biased; enhancer.enhance(&mut output), async {
        active.store(false, Ordering::Release);
        let worker = enhancer.clone();
        tokio::task::spawn_blocking(move || worker.refresh()).await
    });
    result?;
    shutdown??;
    assert_eq!(enhancer.state(), "off");
    assert_eq!(output, original);
    std::fs::write("target/magic-mode-cancelled.txt", output)?;
    Ok(())
}

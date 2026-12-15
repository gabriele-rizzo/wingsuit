//! Model files: where they live and how they get there.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use tokio::io::AsyncWriteExt;

const PARAKEET: &str = "sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8";
const RELEASES: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models";

pub struct ModelPaths {
    pub encoder: PathBuf,
    pub decoder: PathBuf,
    pub joiner: PathBuf,
    pub tokens: PathBuf,
    pub vad: PathBuf,
}

impl ModelPaths {
    pub fn installed(&self) -> bool {
        [&self.encoder, &self.decoder, &self.joiner, &self.tokens, &self.vad].iter().all(|p| p.is_file())
    }
}

/// `%LOCALAPPDATA%\wingsuit\models` on Windows, `~/Library/Application Support/wingsuit/models`
/// on macOS, `$XDG_DATA_HOME/wingsuit/models` (or `~/.local/share`) on Linux.
pub fn models_dir() -> PathBuf {
    let env = |k: &str| std::env::var_os(k).map(PathBuf::from);
    let base = if cfg!(windows) {
        env("LOCALAPPDATA")
    } else if cfg!(target_os = "macos") {
        env("HOME").map(|h| h.join("Library/Application Support"))
    } else {
        env("XDG_DATA_HOME").or_else(|| env("HOME").map(|h| h.join(".local/share")))
    };
    base.unwrap_or_else(std::env::temp_dir).join("wingsuit").join("models")
}

pub fn paths() -> ModelPaths {
    let dir = models_dir();
    let p = dir.join(PARAKEET);
    ModelPaths {
        encoder: p.join("encoder.int8.onnx"),
        decoder: p.join("decoder.int8.onnx"),
        joiner: p.join("joiner.int8.onnx"),
        tokens: p.join("tokens.txt"),
        vad: dir.join("silero_vad.onnx"),
    }
}

/// Download whatever is missing. `progress(done, total)` is called as bytes arrive.
pub async fn download(progress: impl Fn(&str, u64, u64)) -> Result<()> {
    let dir = models_dir();
    tokio::fs::create_dir_all(&dir).await?;
    let paths = paths();
    let client = reqwest::Client::new();

    if !paths.vad.is_file() {
        fetch(&client, &format!("{RELEASES}/silero_vad.onnx"), &paths.vad, "silero_vad.onnx", &progress).await?;
    }
    if !paths.installed() {
        let archive = dir.join(format!("{PARAKEET}.tar.bz2"));
        fetch(&client, &format!("{RELEASES}/{PARAKEET}.tar.bz2"), &archive, PARAKEET, &progress).await?;
        let (a, d) = (archive.clone(), dir.clone());
        tokio::task::spawn_blocking(move || extract(&a, &d)).await??;
        tokio::fs::remove_file(&archive).await.ok();
    }
    if !paths.installed() {
        bail!("models downloaded but files are missing in {}", dir.display());
    }
    Ok(())
}

async fn fetch(client: &reqwest::Client, url: &str, dest: &Path, label: &str, progress: &impl Fn(&str, u64, u64)) -> Result<()> {
    let resp = client.get(url).send().await?.error_for_status().with_context(|| format!("downloading {url}"))?;
    let total = resp.content_length().unwrap_or(0);
    let part = dest.with_extension("part");
    let mut file = tokio::fs::File::create(&part).await?;
    let mut done = 0u64;
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        file.write_all(&chunk).await?;
        done += chunk.len() as u64;
        progress(label, done, total);
    }
    file.flush().await?;
    drop(file);
    tokio::fs::rename(&part, dest).await?;
    Ok(())
}

fn extract(archive: &Path, into: &Path) -> Result<()> {
    let file = std::fs::File::open(archive)?;
    let mut tar = tar::Archive::new(bzip2::read::BzDecoder::new(std::io::BufReader::new(file)));
    tar.unpack(into).context("extracting model archive")?;
    Ok(())
}

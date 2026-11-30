//! Text embeddings, computed in-process on the CPU in pure Rust.
//!
//! The Mac inference engine has no `/v1/embeddings` route (probed 27/11/2026:
//! 404), so Harness embeds locally: `intfloat/multilingual-e5-small` (BERT,
//! 12 layers, 384 dimensions, ~100 languages including Arabic) run with
//! candle, mean-pooled over the attention mask and L2-normalised as E5
//! prescribes. E5 expects `query: ` / `passage: ` prefixes. candle rather than
//! ONNX Runtime: no native library to ship, and it builds on every target
//! (ort has no prebuilt runtime for windows-gnu).
//!
//! The three model files (~470 MB) are downloaded from Hugging Face into
//! `<data dir>/models/multilingual-e5-small/` on first use, pinned to a commit.
//! Set `HARNESS_EMBED_MODEL_DIR` to a folder that already holds them to skip
//! the download.
//!
//! Tests use [`Embedder::hashing`], a deterministic bag-of-words embedding.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, anyhow, bail};
use candle_core::{DType, Device, Tensor};
use candle_nn::VarBuilder;
use candle_transformers::models::bert::{BertModel, Config};
use tokio::sync::OnceCell;

pub const DIM: usize = 384;
const REPO: &str = "intfloat/multilingual-e5-small";
/// Pinned revision of the model repository.
const REVISION: &str = "614241f622f53c4eeff9890bdc4f31cfecc418b3";
const FILES: [&str; 3] = ["config.json", "tokenizer.json", "model.safetensors"];
/// E5 was trained on 512-token inputs; chunks are ~1200 characters, well below.
const MAX_TOKENS: usize = 512;

#[derive(Clone)]
pub struct Embedder(Arc<Kind>);

enum Kind {
    /// Loaded lazily on first use so startup never blocks on a download.
    Bert { dir: PathBuf, model: OnceCell<Arc<Loaded>> },
    Hashing,
}

struct Loaded {
    model: BertModel,
    tokenizer: tokenizers::Tokenizer,
}

impl Embedder {
    pub fn bert(dir: PathBuf) -> Self {
        Self(Arc::new(Kind::Bert { dir, model: OnceCell::new() }))
    }

    pub fn hashing() -> Self {
        Self(Arc::new(Kind::Hashing))
    }

    pub async fn passages(&self, texts: Vec<String>) -> anyhow::Result<Vec<Vec<f32>>> {
        self.run(texts.into_iter().map(|t| format!("passage: {t}")).collect()).await
    }

    pub async fn query(&self, text: &str) -> anyhow::Result<Vec<f32>> {
        let mut v = self.run(vec![format!("query: {text}")]).await?;
        v.pop().context("embedder returned nothing")
    }

    async fn run(&self, texts: Vec<String>) -> anyhow::Result<Vec<Vec<f32>>> {
        match &*self.0 {
            Kind::Hashing => Ok(texts.iter().map(|t| hashing(t)).collect()),
            Kind::Bert { dir, model } => {
                let m = model.get_or_try_init(|| load(dir.clone())).await?.clone();
                tokio::task::spawn_blocking(move || {
                    let mut out = Vec::with_capacity(texts.len());
                    for batch in texts.chunks(16) {
                        out.extend(m.embed(batch)?);
                    }
                    anyhow::Ok(out)
                })
                .await?
            }
        }
    }
}

async fn load(dir: PathBuf) -> anyhow::Result<Arc<Loaded>> {
    let dir = match std::env::var("HARNESS_EMBED_MODEL_DIR").ok().filter(|v| !v.is_empty()) {
        Some(d) => PathBuf::from(d),
        None => {
            download(&dir).await?;
            dir
        }
    };
    tokio::task::spawn_blocking(move || {
        tracing::info!(dir = %dir.display(), "loading embedding model {REPO}");
        let config: Config = serde_json::from_slice(&std::fs::read(dir.join("config.json"))?).context("model config.json")?;
        let mut tokenizer = tokenizers::Tokenizer::from_file(dir.join("tokenizer.json")).map_err(|e| anyhow!("tokenizer.json: {e}"))?;
        tokenizer
            .with_truncation(Some(tokenizers::TruncationParams { max_length: MAX_TOKENS, ..Default::default() }))
            .map_err(|e| anyhow!("tokenizer truncation: {e}"))?;
        tokenizer.with_padding(Some(tokenizers::PaddingParams { strategy: tokenizers::PaddingStrategy::BatchLongest, ..Default::default() }));
        // SAFETY: the weights file is ours, written once by `download` and never modified while mapped.
        let vb = unsafe { VarBuilder::from_mmaped_safetensors(&[dir.join("model.safetensors")], DType::F32, &Device::Cpu)? };
        let model = BertModel::load(vb, &config).context("loading BERT weights")?;
        Ok(Arc::new(Loaded { model, tokenizer }))
    })
    .await?
}

/// Fetch the model files once (temp file + rename, so a crash never leaves a half file).
async fn download(dir: &Path) -> anyhow::Result<()> {
    tokio::fs::create_dir_all(dir).await?;
    let http = reqwest::Client::builder().user_agent("harness/0.1").build()?;
    for f in FILES {
        let dest = dir.join(f);
        if tokio::fs::metadata(&dest).await.is_ok_and(|m| m.len() > 0) {
            continue;
        }
        let url = format!("https://huggingface.co/{REPO}/resolve/{REVISION}/{f}");
        tracing::info!(%url, "downloading embedding model file");
        let mut resp = http.get(&url).send().await?.error_for_status().with_context(|| format!("downloading {url}"))?;
        let tmp = dir.join(format!("{f}.part"));
        let mut out = tokio::fs::File::create(&tmp).await?;
        use tokio::io::AsyncWriteExt;
        while let Some(chunk) = resp.chunk().await? {
            out.write_all(&chunk).await?;
        }
        out.flush().await?;
        drop(out);
        tokio::fs::rename(&tmp, &dest).await?;
    }
    Ok(())
}

impl Loaded {
    fn embed(&self, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
        let enc = self.tokenizer.encode_batch(texts.to_vec(), true).map_err(|e| anyhow!("tokenizing: {e}"))?;
        if enc.is_empty() {
            return Ok(vec![]);
        }
        let len = enc[0].get_ids().len();
        let n = enc.len();
        let flat = |f: &dyn Fn(&tokenizers::Encoding) -> &[u32]| -> Vec<u32> { enc.iter().flat_map(|e| f(e).to_vec()).collect() };
        let dev = &self.model.device;
        let ids = Tensor::from_vec(flat(&|e| e.get_ids()), (n, len), dev)?;
        let types = Tensor::from_vec(flat(&|e| e.get_type_ids()), (n, len), dev)?;
        let mask = Tensor::from_vec(flat(&|e| e.get_attention_mask()), (n, len), dev)?;
        let hidden = self.model.forward(&ids, &types, Some(&mask))?; // (n, len, 384)
        // Mean over real tokens only.
        let m = mask.to_dtype(DType::F32)?.unsqueeze(2)?; // (n, len, 1)
        let summed = hidden.broadcast_mul(&m)?.sum(1)?; // (n, 384)
        let counts = m.sum(1)?.clamp(1e-9, f64::MAX)?; // (n, 1)
        let mean = summed.broadcast_div(&counts)?;
        let norm = mean.sqr()?.sum_keepdim(1)?.sqrt()?.clamp(1e-12, f64::MAX)?;
        let v: Vec<Vec<f32>> = mean.broadcast_div(&norm)?.to_vec2()?;
        if v.first().is_some_and(|r| r.len() != DIM) {
            bail!("embedding model returned {} dimensions, expected {DIM}", v[0].len());
        }
        Ok(v)
    }
}

/// Deterministic test embedding: hashed word counts, L2-normalised.
fn hashing(text: &str) -> Vec<f32> {
    use std::hash::{Hash, Hasher};
    let mut v = vec![0f32; DIM];
    let body = text.strip_prefix("query: ").or_else(|| text.strip_prefix("passage: ")).unwrap_or(text);
    for w in body.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()) {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        w.to_lowercase().hash(&mut h);
        v[(h.finish() % DIM as u64) as usize] += 1.0;
    }
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n > 0.0 {
        v.iter_mut().for_each(|x| *x /= n);
    } else {
        v[0] = 1.0;
    }
    v
}

/// pgvector text literal: `[0.1,0.2,…]`.
pub fn to_pgvector(v: &[f32]) -> String {
    let mut s = String::with_capacity(v.len() * 10 + 2);
    s.push('[');
    for (i, x) in v.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!("{x}"));
    }
    s.push(']');
    s
}

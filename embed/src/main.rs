//! `jig-embed --model <dir>`: loads a sentence-embedding model and answers JSON lines on stdin/stdout
//! (the protocol is in `jig_search::ProcessEmbedder`). Nothing is downloaded: `<dir>` must already hold
//! `config.json`, `tokenizer.json` and `model.safetensors` (the files of the Hugging Face repository).
//!
//! Supported model: BERT-architecture sentence encoders with mean pooling and L2 normalization, such as
//! `intfloat/multilingual-e5-small` (texts get the `query: ` / `passage: ` prefixes the model was trained with).

use std::io::{BufRead, Write};
use std::path::Path;

use candle_core::{DType, Device, Tensor};
use candle_nn::VarBuilder;
use candle_transformers::models::bert::{BertModel, Config};
use serde_json::{Value, json};
use tokenizers::{PaddingParams, Tokenizer, TruncationParams};

/// Texts per forward pass.
const BATCH: usize = 16;
/// Longest input in tokens (the model's limit).
const MAX_TOKENS: usize = 512;

struct Model {
    bert: BertModel,
    tokenizer: Tokenizer,
    device: Device,
    dim: usize,
}

fn device() -> Device {
    #[cfg(feature = "metal")]
    if std::env::var_os("JIG_EMBED_CPU").is_none()
        && let Ok(d) = Device::new_metal(0)
    {
        return d;
    }
    Device::Cpu
}

fn load(dir: &Path) -> Result<Model, String> {
    let need = |name: &str| {
        let p = dir.join(name);
        p.is_file()
            .then_some(p)
            .ok_or_else(|| format!("falta {name} en {}", dir.display()))
    };
    let config_path = need("config.json")?;
    let tokenizer_path = need("tokenizer.json")?;
    let weights_path = need("model.safetensors")?;
    let config: Config =
        serde_json::from_slice(&std::fs::read(config_path).map_err(|e| e.to_string())?)
            .map_err(|e| format!("config.json no se entiende: {e}"))?;
    let mut tokenizer =
        Tokenizer::from_file(tokenizer_path).map_err(|e| format!("tokenizer.json: {e}"))?;
    tokenizer.with_padding(Some(PaddingParams::default()));
    tokenizer
        .with_truncation(Some(TruncationParams {
            max_length: MAX_TOKENS,
            ..Default::default()
        }))
        .map_err(|e| e.to_string())?;
    let device = device();
    let bytes = std::fs::read(weights_path).map_err(|e| e.to_string())?;
    let vb = VarBuilder::from_buffered_safetensors(bytes, DType::F32, &device)
        .map_err(|e| e.to_string())?;
    let dim = config.hidden_size;
    let bert = BertModel::load(vb, &config).map_err(|e| format!("el modelo no cargó: {e}"))?;
    Ok(Model {
        bert,
        tokenizer,
        device,
        dim,
    })
}

impl Model {
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
        let mut out = Vec::with_capacity(texts.len());
        for batch in texts.chunks(BATCH) {
            out.extend(self.batch(batch).map_err(|e| e.to_string())?);
        }
        Ok(out)
    }

    fn batch(&self, texts: &[String]) -> candle_core::Result<Vec<Vec<f32>>> {
        let encodings = self
            .tokenizer
            .encode_batch(texts.to_vec(), true)
            .map_err(|e| candle_core::Error::Msg(e.to_string()))?;
        let rows = encodings.len();
        let width = encodings.first().map_or(0, |e| e.get_ids().len());
        let ids: Vec<u32> = encodings
            .iter()
            .flat_map(|e| e.get_ids().iter().copied())
            .collect();
        let mask: Vec<u32> = encodings
            .iter()
            .flat_map(|e| e.get_attention_mask().iter().copied())
            .collect();
        let ids = Tensor::from_vec(ids, (rows, width), &self.device)?;
        let mask = Tensor::from_vec(mask, (rows, width), &self.device)?;
        let types = ids.zeros_like()?;
        let hidden = self.bert.forward(&ids, &types, Some(&mask))?;
        // Mean over the real tokens, then L2 normalization.
        let m = mask.to_dtype(DType::F32)?.unsqueeze(2)?;
        let summed = hidden.broadcast_mul(&m)?.sum(1)?;
        let counts = m.sum(1)?.clamp(1e-9, f64::MAX)?;
        let mean = summed.broadcast_div(&counts)?;
        let norm = mean.sqr()?.sum_keepdim(1)?.sqrt()?.clamp(1e-12, f64::MAX)?;
        mean.broadcast_div(&norm)?.to_vec2::<f32>()
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut dir = None;
    while let Some(a) = args.next() {
        if a == "--model" {
            dir = args.next();
        }
    }
    let say = |v: Value| {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{v}");
        let _ = out.flush();
    };
    let Some(dir) = dir else {
        say(json!({"error": "uso: jig-embed --model <carpeta del modelo>"}));
        std::process::exit(2);
    };
    let model = match load(Path::new(&dir)) {
        Ok(m) => m,
        Err(e) => {
            say(json!({"error": e}));
            std::process::exit(1);
        }
    };
    let name = Path::new(&dir)
        .file_name()
        .map_or_else(|| "model".into(), |n| n.to_string_lossy().into_owned());
    say(
        json!({"ready": true, "id": format!("candle-bert:{name}:{}", model.dim), "dim": model.dim}),
    );
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        let request: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                say(json!({"error": format!("petición ilegible: {e}")}));
                continue;
            }
        };
        let prefix = if request["role"] == "query" {
            "query: "
        } else {
            "passage: "
        };
        let texts: Vec<String> = request["texts"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(|t| format!("{prefix}{t}"))
                    .collect()
            })
            .unwrap_or_default();
        match model.embed(&texts) {
            Ok(vectors) => say(json!({"vectors": vectors})),
            Err(e) => say(json!({"error": e})),
        }
    }
}

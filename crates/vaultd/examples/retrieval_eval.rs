//! Private, reproducible retrieval experiments. Never commit note copies or raw results.
use clap::Parser;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fs,
    path::PathBuf,
    sync::Arc,
    time::Instant,
};
use vault_core::{IndexRequest, SearchMode, SearchRequest};
use vaultd::{
    ChunkingConfig,
    qdrant::{EMBEDDING_MODEL, QdrantConfig, QdrantStore},
    retrieval::RankingConfig,
    service::VaultService,
    storage::SqliteStore,
};

#[derive(Parser)]
struct Args {
    #[arg(long)]
    vault: PathBuf,
    #[arg(long)]
    data: PathBuf,
    /// Dedicated collection; this tool never migrates or deletes collections.
    #[arg(long)]
    collection: String,
    #[arg(long)]
    qdrant_config: PathBuf,
    #[arg(long)]
    questions: PathBuf,
    #[arg(long)]
    output: PathBuf,
    /// Complete index and query settings in TOML; omitted settings use defaults.
    #[arg(long)]
    profile: Option<PathBuf>,
    #[arg(long, default_value = "dev")]
    split: String,
    #[arg(long, value_delimiter = ',', default_value = "keyword,semantic,hybrid")]
    modes: Vec<String>,
    /// Warmed repetitions per mode; use zero during parameter selection.
    #[arg(long, default_value_t = 200)]
    runs: usize,
    /// Reuse an already indexed profile when changing only ranking settings.
    #[arg(long)]
    skip_index: bool,
}
#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    #[serde(default)]
    chunking: ChunkingConfig,
    #[serde(default)]
    ranking: RankingConfig,
}
#[derive(Deserialize)]
struct Questions {
    review_status: String,
    questions: Vec<Question>,
}
#[derive(Deserialize)]
struct Question {
    id: String,
    split: String,
    category: String,
    query: String,
    evidence: Vec<Evidence>,
}
#[derive(Deserialize)]
struct Evidence {
    file: PathBuf,
    start_line: usize,
    end_line: usize,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let args = Args::parse();
    if !["dev", "holdout"].contains(&args.split.as_str()) {
        return Err("split must be dev or holdout".into());
    }
    let modes: Vec<SearchMode> = args
        .modes
        .iter()
        .map(|mode| serde_json::from_value(json!(mode)))
        .collect::<Result<_, _>>()?;
    let profile: Profile = args
        .profile
        .as_ref()
        .map(|p| -> Result<_, Box<dyn Error>> { Ok(toml::from_str(&fs::read_to_string(p)?)?) })
        .transpose()?
        .unwrap_or_default();
    profile.chunking.validate()?;
    profile.ranking.validate()?;
    let question_bytes = fs::read(&args.questions)?;
    let questions: Questions = serde_json::from_slice(&question_bytes)?;
    if !questions.questions.iter().any(|q| q.split == args.split) {
        return Err("selected split contains no questions".into());
    }
    let vault = fs::canonicalize(&args.vault)?;
    let mut corpus = BTreeMap::new();
    let files = vaultd::files::VaultFiles::new(&vault)?;
    for path in files.scan()? {
        let bytes = fs::read(vault.join(&path))?;
        corpus.insert(path, format!("{:x}", Sha256::digest(bytes)));
    }
    let mut question_ids = BTreeSet::new();
    for question in &questions.questions {
        if !question_ids.insert(&question.id) {
            return Err("duplicate question ID".into());
        }
        let mut evidence = BTreeSet::new();
        for span in &question.evidence {
            if !corpus.contains_key(&span.file)
                || !evidence.insert((&span.file, span.start_line, span.end_line))
            {
                return Err("evidence must be unique and refer to a selected corpus file".into());
            }
        }
    }
    let corpus_hash = format!("{:x}", Sha256::digest(serde_json::to_vec(&corpus)?));
    let vectors = Arc::new(QdrantStore::with_options(
        &QdrantConfig::load(&args.qdrant_config)?,
        &args.collection,
        profile.chunking.clone(),
    )?);
    let service = VaultService::open_with_options(
        &vault,
        &args.data,
        vectors,
        profile.chunking.clone(),
        profile.ranking.clone(),
    )
    .await?;
    let imported = if args.skip_index {
        None
    } else {
        Some(
            service
                .index(IndexRequest {
                    vault_path: vault.clone(),
                    files: vec![],
                })
                .await?,
        )
    };
    let store = SqliteStore::open_existing_with_config(
        &args.data.join("metadata.sqlite"),
        profile.chunking.clone(),
    )?;
    let chunks = store.list()?;
    let mut tokenizer =
        tokenizers::Tokenizer::from_file(vaultd::tokenizer_path()).map_err(|e| e.to_string())?;
    tokenizer.with_truncation(None).map_err(|e| e.to_string())?;
    tokenizer.with_padding(None);
    let mut lengths = chunks
        .iter()
        .map(|c| {
            tokenizer
                .encode(format!("passage: {}", c.chunk.text), true)
                .map(|t| t.len())
                .map_err(|e| e.to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    lengths.sort_unstable();
    let mut report = json!({"review_status":questions.review_status,"questions_hash":format!("{:x}", Sha256::digest(&question_bytes)),"tokenizer_revision":vaultd::TOKENIZER_REVISION,"tokenizer_sha256":vaultd::TOKENIZER_SHA256,"split":args.split,"corpus_hash":corpus_hash,"corpus":corpus,"profile":profile,"profile_hash":profile.chunking.fingerprint(),"model":EMBEDDING_MODEL,"collection":args.collection,"chunk_count":chunks.len(),"token_lengths":lengths,"import":imported,"queries":[],"metrics":[],"performance":[]});
    for mode in modes {
        for question in questions.questions.iter().filter(|q| q.split == args.split) {
            let began = Instant::now();
            let mut row = json!({"id":question.id,"category":question.category,"mode":mode,"evidence_total":question.evidence.len()});
            match service
                .search(SearchRequest {
                    vault_path: vault.clone(),
                    query: question.query.clone(),
                    mode,
                    files: vec![],
                    limit: Some(5),
                })
                .await
            {
                Ok(hits) => {
                    let mut found = 0;
                    let mut first = None;
                    for evidence in &question.evidence {
                        let source = fs::read_to_string(vault.join(&evidence.file))?;
                        let (start, end) = evidence_span(&source, evidence)?;
                        for k in 1..=hits.len() {
                            let mut intervals: Vec<_> = hits[..k]
                                .iter()
                                .filter(|hit| hit.stored.chunk.file_path == evidence.file)
                                .map(|hit| (hit.stored.chunk.start_byte, hit.stored.chunk.end_byte))
                                .collect();
                            intervals.sort_unstable();
                            let mut reached = start;
                            for (a, b) in intervals {
                                if a <= reached {
                                    reached = reached.max(b);
                                }
                            }
                            if reached >= end {
                                found += 1;
                                first = Some(first.map_or(k, |old: usize| old.min(k)));
                                break;
                            }
                        }
                    }
                    row["evidence_found"] = json!(found);
                    row["evidence_total"] = json!(question.evidence.len());
                    row["first_evidence_rank"] = json!(first);
                    row["recall_at_5"] = if question.evidence.is_empty() {
                        Value::Null
                    } else {
                        json!(found as f64 / question.evidence.len() as f64)
                    };
                    row["reciprocal_rank"] = if question.evidence.len() == 1 {
                        json!(first.map_or(0.0, |k| 1.0 / k as f64))
                    } else {
                        Value::Null
                    };
                    row["hits"] = serde_json::to_value(hits)?;
                }
                Err(error) => {
                    row["error"] = json!({"code":error.code(),"message":error.to_string()})
                }
            }
            row["milliseconds"] = json!(began.elapsed().as_secs_f64() * 1000.0);
            report["queries"].as_array_mut().unwrap().push(row);
        }
        let rows: Vec<_> = report["queries"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["mode"] == json!(mode))
            .collect();
        let answerable: Vec<_> = rows
            .iter()
            .filter(|r| r["evidence_total"].as_u64().unwrap() > 0)
            .collect();
        let single: Vec<_> = rows
            .iter()
            .filter(|r| r["evidence_total"].as_u64() == Some(1))
            .collect();
        let mean = |rows: &[&&Value], field: &str| {
            if rows.is_empty() {
                None
            } else {
                Some(
                    rows.iter()
                        .map(|r| r[field].as_f64().unwrap_or(0.0))
                        .sum::<f64>()
                        / rows.len() as f64,
                )
            }
        };
        let metrics = json!({"mode":mode,"recall_at_5":mean(&answerable,"recall_at_5"),"mrr":mean(&single,"reciprocal_rank"),"answerable_questions":answerable.len(),"single_questions":single.len(),"first_hit_questions":single.iter().filter(|r|r["first_evidence_rank"].as_u64()==Some(1)).count(),"errors":rows.iter().filter(|r|r.get("error").is_some()).count(),"no_answer_candidates":rows.iter().filter(|r|r["evidence_total"].as_u64()==Some(0)).map(|r|json!({"id":r["id"],"candidates":r["hits"].as_array().map(Vec::len)})).collect::<Vec<_>>()});
        report["metrics"].as_array_mut().unwrap().push(metrics);
        let request = SearchRequest {
            vault_path: vault.clone(),
            query: "Rust".into(),
            mode,
            files: vec![],
            limit: Some(5),
        };
        if args.runs > 0 {
            let _ = service.search(request.clone()).await;
            let mut times = Vec::new();
            let mut failures = Vec::new();
            for _ in 0..args.runs {
                let began = Instant::now();
                if let Err(error) = service.search(request.clone()).await {
                    failures.push(error.to_string());
                }
                times.push(began.elapsed().as_secs_f64() * 1000.0);
            }
            times.sort_by(f64::total_cmp);
            let percentile =
                |p: f64| times[((times.len() as f64 * p).ceil() as usize).saturating_sub(1)];
            report["performance"].as_array_mut().unwrap().push(json!({"mode":mode,"runs":args.runs,"concurrency":1,"limit":5,"query":"Rust","p50_ms":percentile(0.50),"p95_ms":percentile(0.95),"failures":failures}));
        }
        if let Some(parent) = args.output.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&args.output, serde_json::to_vec_pretty(&report)?)?;
        eprintln!("Completed {mode:?}; results contain private source text.");
    }
    Ok(())
}

fn evidence_span(source: &str, evidence: &Evidence) -> Result<(usize, usize), Box<dyn Error>> {
    let lines: Vec<_> = source.split_inclusive('\n').collect();
    if evidence.start_line == 0
        || evidence.end_line < evidence.start_line
        || evidence.end_line > lines.len()
    {
        return Err("invalid evidence line range".into());
    }
    let start: usize = lines[..evidence.start_line - 1]
        .iter()
        .map(|s| s.len())
        .sum();
    let end: usize = lines[..evidence.end_line].iter().map(|s| s.len()).sum();
    let selected = &source[start..end];
    if selected.trim().is_empty() {
        return Err("evidence must contain source content".into());
    }
    let leading = selected.len() - selected.trim_start().len();
    Ok((start + leading, start + selected.trim_end().len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn evidence_bytes_preserve_utf8_and_crlf() {
        let source = "标题\r\n  证据 Rust 🦀  \r\nlast\n";
        let evidence = Evidence {
            file: "note.md".into(),
            start_line: 2,
            end_line: 2,
        };
        let (start, end) = evidence_span(source, &evidence).unwrap();
        assert_eq!(&source[start..end], "证据 Rust 🦀");
        assert_eq!(start, "标题\r\n  ".len());
    }
    #[test]
    fn invalid_or_blank_evidence_cannot_receive_credit() {
        for (start, end) in [(0, 1), (2, 1), (1, 3), (2, 2)] {
            assert!(
                evidence_span(
                    "text\n  \n",
                    &Evidence {
                        file: "note.md".into(),
                        start_line: start,
                        end_line: end
                    }
                )
                .is_err()
            );
        }
    }
}

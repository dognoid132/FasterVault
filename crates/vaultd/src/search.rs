use crate::{
    files::resolve_path as resolve_index_path,
    storage::{ChunkChanges, PendingUpdate, ReadSnapshot, SCHEMA_VERSION, SqliteStore, StoreError},
};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    cmp::Reverse,
    collections::{BTreeSet, HashMap},
    error::Error,
    fmt, fs,
    fs::{File, OpenOptions},
    io::{self, Write},
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};
use tantivy::{
    Index, TantivyDocument, Term,
    collector::TopDocs,
    query::{BooleanQuery, BoostQuery, ConstScoreQuery, Occur, Query, QueryParser, TermQuery},
    query_grammar::{self, Delimiter, UserInputAst, UserInputLeaf},
    schema::{
        Field, INDEXED, IndexRecordOption, STORED, STRING, Schema, TextFieldIndexing, TextOptions,
        Value,
    },
    tokenizer::{LowerCaser, TextAnalyzer, Token, TokenFilter, TokenStream, Tokenizer},
};
use tantivy_jieba::JiebaTokenizer;
use vault_core::{RebuildSummary, SearchHit, StoredChunk};

const INDEX_VERSION: u32 = 4;
const ANALYZER_VERSION: &str = "jieba-search-unicode-words-lower-v1";
const TOKENIZER_NAME: &str = "vault_bilingual";
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(0);
type Result<T> = std::result::Result<T, SearchError>;

#[derive(Debug)]
pub enum SearchError {
    Io(io::Error),
    Storage(StoreError),
    Tantivy(tantivy::TantivyError),
    Json(serde_json::Error),
    Invalid(String),
    BadRequest(String),
    Missing,
    Stale,
    Busy,
}

impl fmt::Display for SearchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "index I/O: {e}"),
            Self::Storage(e) => write!(f, "{e}"),
            Self::Tantivy(e) => write!(f, "Tantivy: {e}"),
            Self::Json(e) => write!(f, "index metadata: {e}"),
            Self::Invalid(message) | Self::BadRequest(message) => write!(f, "{message}"),
            Self::Missing => write!(f, "missing CURRENT; run index or rebuild first"),
            Self::Stale => write!(
                f,
                "index is stale: snapshot does not match SQLite; incremental update cannot repair it; rebuild into fresh storage"
            ),
            Self::Busy => write!(f, "index rebuild is locked; retry after it finishes"),
        }
    }
}
impl Error for SearchError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Storage(e) => Some(e),
            Self::Tantivy(e) => Some(e),
            Self::Json(e) => Some(e),
            Self::Invalid(_) | Self::BadRequest(_) | Self::Missing | Self::Stale | Self::Busy => {
                None
            }
        }
    }
}
impl From<io::Error> for SearchError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}
impl From<StoreError> for SearchError {
    fn from(error: StoreError) -> Self {
        Self::Storage(error)
    }
}
impl From<tantivy::TantivyError> for SearchError {
    fn from(error: tantivy::TantivyError) -> Self {
        Self::Tantivy(error)
    }
}
impl From<serde_json::Error> for SearchError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    sqlite_schema: i64,
    analyzer: String,
    vault_root: String,
    fingerprint: String,
    indexed_chunks: usize,
    profile: String,
}

/// Rebuilds and searches immutable index generations from SQLite snapshots.
pub struct SearchIndex {
    directory: PathBuf,
}

impl SearchIndex {
    pub fn new(directory: &Path) -> Self {
        Self {
            directory: directory.to_path_buf(),
        }
    }

    pub fn rebuild(&self, store: &mut SqliteStore) -> Result<RebuildSummary> {
        let _guard = store.standalone_build_guard()?;
        self.rebuild_with_hook(store, || Ok(()))
    }

    pub fn apply_changes(
        &self,
        store: &mut SqliteStore,
        changes: &ChunkChanges,
    ) -> Result<RebuildSummary> {
        let _guard = store.standalone_build_guard()?;
        self.build(store, Some(changes), None, || Ok(()))
    }

    pub(crate) fn apply_pending(
        &self,
        store: &mut SqliteStore,
        pending: &PendingUpdate,
    ) -> Result<RebuildSummary> {
        let snapshot = store.read_snapshot()?;
        if snapshot.vault_root != pending.vault_root
            || snapshot.fingerprint != pending.outcome.changes.after
        {
            return Err(invalid("pending target does not match SQLite"));
        }
        drop(snapshot);
        if let Some(name) = current_generation(&self.directory)? {
            let fields = Fields::new();
            let (manifest, _, _) = open_generation(&self.directory.join(name), &fields)?;
            if manifest.fingerprint == pending.outcome.changes.after {
                let target = self.validate_target(store)?;
                let receipt = self
                    .directory
                    .join(format!(".{}.build", pending.generation()));
                match fs::symlink_metadata(&receipt) {
                    Ok(metadata)
                        if metadata.file_type().is_dir()
                            && fs::read_dir(&receipt)
                                .is_ok_and(|mut entries| entries.next().is_none()) =>
                    {
                        if let Err(error) = fs::remove_dir(&receipt) {
                            tracing::warn!(%error, "Index validated; remove its leftover build receipt manually");
                        }
                    }
                    Ok(_) => tracing::warn!(
                        "Index validated; unexpected build receipt left for manual inspection"
                    ),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => {
                        tracing::warn!(%error, "Index validated; cannot inspect leftover build receipt")
                    }
                }
                return Ok(target);
            }
            if Some(&manifest.fingerprint) != pending.outcome.changes.before.as_ref() {
                return Err(SearchError::Stale);
            }
        } else if pending.outcome.changes.before.is_some() {
            return Err(invalid(
                "missing CURRENT for an existing snapshot; the saved delta cannot reconstruct a lost index",
            ));
        }
        let result = self.build(
            store,
            Some(&pending.outcome.changes),
            Some(&pending.generation()),
            || Ok(()),
        )?;
        self.validate_target(store)?;
        Ok(result)
    }

    pub(crate) fn validate_startup(
        &self,
        store: &mut SqliteStore,
        pending: Option<&PendingUpdate>,
    ) -> Result<()> {
        if let Some(pending) = pending {
            if let Some(name) = current_generation(&self.directory)? {
                let (manifest, _, _) = open_generation(&self.directory.join(name), &Fields::new())?;
                if manifest.vault_root != pending.vault_root {
                    return Err(invalid("index belongs to another Vault"));
                }
                if manifest.fingerprint == pending.outcome.changes.after {
                    self.validate_target(store)?;
                } else if Some(&manifest.fingerprint) != pending.outcome.changes.before.as_ref() {
                    return Err(SearchError::Stale);
                }
            } else if pending.outcome.changes.before.is_some() {
                return Err(SearchError::Missing);
            }
        } else {
            self.is_ready(store)?;
        }
        Ok(())
    }

    pub(crate) fn validate_target(&self, store: &mut SqliteStore) -> Result<RebuildSummary> {
        let view = self.open_snapshot(store, &[], || Ok(()))?;
        validate_documents(&view.reader.searcher(), &view.fields, &view.snapshot.chunks)?;
        Ok(RebuildSummary {
            generation: current_generation(&self.directory)?.ok_or(SearchError::Missing)?,
            indexed_chunks: view.snapshot.chunks.len(),
            snapshot: view.snapshot.fingerprint.clone(),
        })
    }

    fn rebuild_with_hook(
        &self,
        store: &mut SqliteStore,
        after_build: impl FnOnce() -> Result<()>,
    ) -> Result<RebuildSummary> {
        self.build(store, None, None, after_build)
    }

    fn build(
        &self,
        store: &mut SqliteStore,
        changes: Option<&ChunkChanges>,
        reserved_generation: Option<&str>,
        after_build: impl FnOnce() -> Result<()>,
    ) -> Result<RebuildSummary> {
        // Release the initial read transaction before the expensive index build.
        let (vault_root, fingerprint, chunks, profile) = {
            let snapshot = store.read_snapshot()?;
            (
                snapshot.vault_root,
                snapshot.fingerprint,
                snapshot.chunks,
                snapshot.profile,
            )
        };
        let directory = resolve_index_path(&self.directory)?;
        if directory.starts_with(&vault_root) {
            return Err(invalid("index directory must be outside the Vault"));
        }
        // The index root is program-owned. Crash leftovers without CURRENT need
        // manual cleanup; do not adopt an unrelated nonempty directory.
        if !directory.join("CURRENT").exists() {
            match fs::read_dir(&directory) {
                Ok(mut entries) => {
                    if entries.any(|entry| {
                        entry.map_or(true, |e| {
                            let name = e.file_name();
                            name != "REBUILD.lock"
                                && name != "READERS.lock"
                                && !reserved_generation.is_some_and(|g| {
                                    name == g || name == format!(".{g}.build").as_str()
                                })
                        })
                    }) {
                        return Err(invalid(
                            "nonempty index directory has no CURRENT; use an empty directory or clean it manually",
                        ));
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        fs::create_dir_all(&directory)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join("REBUILD.lock"))?;
        FileExt::try_lock_exclusive(&lock).map_err(|error| {
            if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() {
                SearchError::Busy
            } else {
                SearchError::Io(error)
            }
        })?;

        let previous = current_generation(&directory)?;
        if let Some(name) = &previous {
            let manifest: Manifest =
                serde_json::from_slice(&fs::read(directory.join(name).join("snapshot.json"))?)?;
            if manifest.vault_root != vault_root {
                return Err(invalid("index belongs to another Vault"));
            }
        }
        let _ = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join("READERS.lock"))?;

        if changes.is_some_and(|delta| delta.after != fingerprint) {
            return Err(invalid(
                "chunk changes do not describe the current SQLite snapshot",
            ));
        }
        let fields = Fields::new();
        // Pin the old generation while copying its immutable files for a delta update.
        let incremental_source = if let (Some(delta), Some(name)) = (changes, previous.as_ref()) {
            let access = open_index_lock(&directory)?;
            FileExt::lock_shared(&access)?;
            let source = directory.join(name);
            let (manifest, index, reader) = open_generation(&source, &fields)?;
            if delta.before.as_deref() != Some(manifest.fingerprint.as_str()) {
                return Err(SearchError::Stale);
            }
            if manifest.fingerprint == fingerprint
                && delta.upsert.is_empty()
                && delta.deleted.is_empty()
            {
                let snapshot = store.read_snapshot()?;
                if snapshot.fingerprint != fingerprint {
                    return Err(SearchError::Stale);
                }
                return Ok(RebuildSummary {
                    generation: name.clone(),
                    indexed_chunks: chunks.len(),
                    snapshot: fingerprint,
                });
            }
            drop(reader);
            drop(index);
            Some((source, access))
        } else {
            None
        };

        let generation = format!(
            "generation-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|e| SearchError::Invalid(e.to_string()))?
                .as_nanos(),
            NEXT_GENERATION.fetch_add(1, Ordering::Relaxed)
        );
        let generation = reserved_generation.unwrap_or(&generation).to_owned();
        let mut pending = if reserved_generation.is_some() {
            prepare_replay_generation(&directory, &generation)?
        } else {
            prepare_generation(&directory, &generation)?
        };
        let path = &pending.path;
        let incremental = incremental_source.is_some();
        let index = if let Some((source, access)) = incremental_source {
            for entry in fs::read_dir(source)? {
                let entry = entry?;
                let name = entry.file_name();
                if name == ".fastervault-generation" || name == "snapshot.json" {
                    continue;
                }
                if !entry.file_type()?.is_file() {
                    return Err(invalid("index entries must be regular files"));
                }
                let destination = path.join(name);
                fs::copy(entry.path(), &destination)?;
                File::open(destination)?.sync_all()?;
            }
            drop(access);
            Index::open_in_dir(path)?
        } else {
            Index::create_in_dir(path, fields.schema.clone())?
        };
        register_analyzer(&index);
        let mut writer = index.writer_with_num_threads::<TantivyDocument>(1, 50_000_000)?;
        let additions = match (incremental, changes) {
            (true, Some(delta)) => {
                for id in &delta.deleted {
                    writer.delete_term(Term::from_field_i64(fields.chunk_id, *id));
                }
                &delta.upsert
            }
            _ => &chunks,
        };
        for stored in additions {
            let mut document = TantivyDocument::default();
            document.add_i64(fields.chunk_id, stored.chunk_id);
            document.add_text(fields.chunk_hash, chunk_hash(stored));
            document.add_text(
                fields.title,
                std::iter::once(
                    stored
                        .chunk
                        .file_path
                        .file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                )
                .chain(stored.chunk.heading_path.iter().cloned())
                .collect::<Vec<_>>()
                .join(" / "),
            );
            document.add_text(fields.text, &stored.chunk.text);
            document.add_text(fields.file_path, path_text(&stored.chunk.file_path)?);
            writer.add_document(document)?;
        }
        writer.commit()?;
        drop(writer);
        let manifest = Manifest {
            version: INDEX_VERSION,
            sqlite_schema: SCHEMA_VERSION,
            analyzer: ANALYZER_VERSION.to_owned(),
            vault_root: vault_root.clone(),
            fingerprint: fingerprint.clone(),
            indexed_chunks: chunks.len(),
            profile,
        };
        let mut metadata = File::create(path.join("snapshot.json"))?;
        metadata.write_all(&serde_json::to_vec_pretty(&manifest)?)?;
        metadata.sync_all()?;
        let reader = index.reader()?;
        if reader.searcher().num_docs() != chunks.len() as u64 {
            return Err(invalid("built index has an unexpected document count"));
        }
        validate_documents(&reader.searcher(), &fields, &chunks)?;
        drop(reader);
        drop(metadata);
        drop(index);
        #[cfg(unix)]
        File::open(path)?.sync_all()?;
        // The private hook allows deterministic failure and concurrency regressions.
        after_build()?;
        // Readers finish before publication and cleanup; the expensive build stays concurrent.
        let access_lock = open_index_lock(&directory)?;
        FileExt::lock_exclusive(&access_lock)?;
        let snapshot = store.read_snapshot()?;
        if snapshot.vault_root != vault_root || snapshot.fingerprint != fingerprint {
            return Err(invalid("SQLite changed during rebuild; run rebuild again"));
        }
        // Hold the verified SQLite snapshot through the atomic publication.
        let mut pointer = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&pending.pointer)?;
        writeln!(pointer, "{generation}")?;
        pointer.sync_all()?;
        drop(pointer);
        fs::rename(&pending.pointer, directory.join("CURRENT"))?;
        pending.published = true;
        drop(snapshot);
        // Only remove the directory replaced by this publication. Do not scan history.
        let cleanup = (|| -> io::Result<()> {
            sync_directory(&directory)?;
            if let Some(previous) = &previous {
                fs::remove_dir_all(directory.join(previous))?;
            }
            Ok(())
        })();
        if let Err(error) = cleanup {
            tracing::warn!(%generation, %error, directory = %directory.display(), "Index published; old index removal failed, inspect leftover directories manually");
        }
        Ok(RebuildSummary {
            generation,
            indexed_chunks: chunks.len(),
            snapshot: fingerprint,
        })
    }

    pub fn search(
        &self,
        store: &mut SqliteStore,
        input: &str,
        limit: usize,
        requested: &[PathBuf],
    ) -> Result<Vec<SearchHit>> {
        store.require_no_pending()?;
        self.search_with_hook(store, input, limit, requested, || Ok(()))
    }

    fn search_with_hook(
        &self,
        store: &mut SqliteStore,
        input: &str,
        limit: usize,
        requested: &[PathBuf],
        after_lock: impl FnOnce() -> Result<()>,
    ) -> Result<Vec<SearchHit>> {
        if !(1..=50).contains(&limit) {
            return Err(bad_request("limit must be between 1 and 50"));
        }
        if input.trim().is_empty() {
            return Err(bad_request("query must contain searchable terms"));
        }
        let view = self.open_snapshot(store, requested, after_lock)?;
        let candidates = view.keyword(
            input,
            limit,
            false,
            crate::retrieval::RankingConfig::default().title_boost,
        )?;
        view.hydrate(candidates)
    }

    /// Pins one snapshot for all keyword/vector channels and the final source lookup.
    pub(crate) fn query_session<'a>(
        &self,
        store: &'a mut SqliteStore,
        requested: &[PathBuf],
    ) -> Result<ValidatedIndex<'a>> {
        store.require_no_pending()?;
        self.open_snapshot(store, requested, || Ok(()))
    }

    /// Validates the same snapshot and index metadata used by search, without a fake query.
    pub fn is_ready(&self, store: &mut SqliteStore) -> Result<bool> {
        if store.has_pending()? {
            return Ok(false);
        }
        match self.validate_target(store) {
            Ok(_) => Ok(true),
            Err(
                SearchError::Missing
                | SearchError::Stale
                | SearchError::Storage(StoreError::NotImported),
            ) => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn open_snapshot<'a>(
        &self,
        store: &'a mut SqliteStore,
        requested: &[PathBuf],
        after_lock: impl FnOnce() -> Result<()>,
    ) -> Result<ValidatedIndex<'a>> {
        match fs::symlink_metadata(self.directory.join("CURRENT")) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(SearchError::Missing);
            }
            Err(error) => return Err(error.into()),
            Ok(metadata) if !metadata.file_type().is_file() => {
                return Err(invalid("CURRENT must be a regular file"));
            }
            _ => {}
        }
        // Hold this lock until the reader, searcher, and SQLite snapshot have been dropped.
        let access_lock = open_index_lock(&self.directory)?;
        FileExt::lock_shared(&access_lock)?;
        after_lock()?;
        let generation = current_generation(&self.directory)?.ok_or(SearchError::Missing)?;
        let fields = Fields::new();
        let (manifest, index, reader) = open_generation(&self.directory.join(generation), &fields)?;
        // A stale database must not hide a corrupt or incompatible physical index.
        let snapshot = store.read_snapshot()?;
        if manifest.vault_root != snapshot.vault_root {
            return Err(invalid(
                "index belongs to another Vault; use the correct index directory",
            ));
        }
        if manifest.profile != snapshot.profile {
            return Err(invalid("keyword index profile mismatch; use fresh storage"));
        }
        if manifest.fingerprint != snapshot.fingerprint {
            return Err(SearchError::Stale);
        }
        if manifest.indexed_chunks != snapshot.chunks.len() {
            return Err(invalid(
                "index document count does not match its snapshot; run rebuild",
            ));
        }
        let paths = selected_paths(&snapshot.files, requested)?;
        Ok(ValidatedIndex {
            snapshot,
            paths,
            fields,
            index,
            reader,
            _access_lock: access_lock,
        })
    }
}

// Fields drop in declaration order: release the file lock only after the index reader.
pub(crate) struct ValidatedIndex<'a> {
    snapshot: ReadSnapshot<'a>,
    paths: BTreeSet<String>,
    fields: Fields,
    index: Index,
    reader: tantivy::IndexReader,
    _access_lock: File,
}

impl ValidatedIndex<'_> {
    pub(crate) fn fingerprint(&self) -> &str {
        &self.snapshot.fingerprint
    }

    pub(crate) fn files(&self) -> Vec<PathBuf> {
        self.paths.iter().map(PathBuf::from).collect()
    }

    pub(crate) fn keyword(
        &self,
        input: &str,
        limit: usize,
        natural: bool,
        title_boost: f32,
    ) -> Result<Vec<(i64, f32)>> {
        if !(1..=200).contains(&limit) || !title_boost.is_finite() || title_boost <= 0.0 {
            return Err(bad_request("invalid candidate limit or title boost"));
        }
        let fields = &self.fields;
        let mut parser = QueryParser::for_index(&self.index, vec![fields.title, fields.text]);
        parser.set_conjunction_by_default();
        parser.set_field_boost(fields.title, title_boost);
        let mut analyzer = analyzer();
        let mut query: Box<dyn Query> = if natural {
            let mut stream = analyzer.token_stream(input);
            let mut words = BTreeSet::new();
            while stream.advance() {
                words.insert(stream.token().text.clone());
            }
            if words.is_empty() {
                return Ok(vec![]);
            }
            Box::new(BooleanQuery::union(
                words
                    .into_iter()
                    .flat_map(|word| {
                        [fields.title, fields.text].into_iter().map(move |field| {
                            let term = Box::new(TermQuery::new(
                                Term::from_field_text(field, &word),
                                IndexRecordOption::WithFreqs,
                            )) as Box<dyn Query>;
                            if field == fields.title {
                                Box::new(BoostQuery::new(term, title_boost)) as Box<dyn Query>
                            } else {
                                term
                            }
                        })
                    })
                    .collect(),
            ))
        } else {
            let ast = query_grammar::parse_query(input)
                .map_err(|e| bad_request(format!("invalid query syntax: {e:?}")))?;
            parser
                .build_query_from_user_input_ast(ast.clone())
                .map_err(|e| bad_request(format!("invalid query: {e}")))?;
            compile_query(ast, &parser, fields, &mut analyzer, title_boost)?
        };
        let mut terms = 0;
        query.query_terms(&mut |_, _| terms += 1);
        if terms == 0 {
            return Err(bad_request("query must contain searchable terms"));
        }
        if !self.paths.is_empty() {
            let filter = BooleanQuery::union(
                self.paths
                    .iter()
                    .map(|path| {
                        Box::new(TermQuery::new(
                            Term::from_field_text(fields.file_path, path),
                            IndexRecordOption::Basic,
                        )) as Box<dyn Query>
                    })
                    .collect(),
            );
            query = Box::new(BooleanQuery::intersection(vec![
                query,
                Box::new(ConstScoreQuery::new(Box::new(filter), 0.0)),
            ]));
        }
        let searcher = self.reader.searcher();
        let invalid_document = Arc::new(AtomicBool::new(false));
        let failed = invalid_document.clone();
        let chunk_id = fields.chunk_id;
        // Break ties inside Top-K, before a smaller stable ID can be discarded.
        // Use existing stored IDs so this fix does not invalidate persisted indexes.
        let collector =
            TopDocs::with_limit(limit).tweak_score(move |segment: &tantivy::SegmentReader| {
                let store = segment.get_store_reader(1).ok();
                let failed = failed.clone();
                move |doc, score: f32| {
                    let id = store
                        .as_ref()
                        .and_then(|store| store.get::<TantivyDocument>(doc).ok())
                        .and_then(|document| {
                            document
                                .get_first(chunk_id)
                                .and_then(|value| value.as_i64())
                        });
                    match id {
                        Some(id) if id > 0 && score.is_finite() => (score, Reverse(id)),
                        _ => {
                            failed.store(true, Ordering::Relaxed);
                            (f32::NEG_INFINITY, Reverse(i64::MAX))
                        }
                    }
                }
            });
        let top = searcher.search(&query, &collector)?;
        // Scoring callbacks cannot return errors. Never turn a failed read into a partial success.
        if invalid_document.load(Ordering::Relaxed) {
            return Err(invalid(
                "cannot read a valid chunk ID and score from the keyword index",
            ));
        }
        Ok(top
            .into_iter()
            .map(|((score, Reverse(id)), _)| (id, score))
            .collect())
    }

    pub(crate) fn resolve_candidates(
        &self,
        candidates: &[(i64, f32)],
    ) -> Result<Vec<&StoredChunk>> {
        let mut seen = BTreeSet::new();
        candidates
            .iter()
            .map(|(id, score)| {
                // read_chunks orders this snapshot by chunk_id; reuse it without a lookup table.
                let index = self
                    .snapshot
                    .chunks
                    .binary_search_by_key(id, |chunk| chunk.chunk_id)
                    .map_err(|_| {
                        invalid("retrieved chunk is missing from SQLite; index state is incomplete")
                    })?;
                let stored = &self.snapshot.chunks[index];
                if !score.is_finite()
                    || !seen.insert(*id)
                    || (!self.paths.is_empty()
                        && !self.paths.contains(path_text(&stored.chunk.file_path)?))
                {
                    return Err(invalid(
                        "retrieval returned an invalid or out-of-scope result",
                    ));
                }
                Ok(stored)
            })
            .collect()
    }

    pub(crate) fn hydrate(&self, candidates: Vec<(i64, f32)>) -> Result<Vec<SearchHit>> {
        Ok(self
            .resolve_candidates(&candidates)?
            .into_iter()
            .zip(candidates)
            .map(|(stored, (_, score))| SearchHit {
                score,
                stored: stored.clone(),
            })
            .collect())
    }
}

struct Fields {
    schema: Schema,
    chunk_id: Field,
    chunk_hash: Field,
    title: Field,
    text: Field,
    file_path: Field,
}
impl Fields {
    fn new() -> Self {
        let mut builder = Schema::builder();
        let chunk_id = builder.add_i64_field("chunk_id", STORED | INDEXED);
        let chunk_hash = builder.add_text_field("chunk_hash", STORED);
        let options = TextOptions::default().set_indexing_options(
            TextFieldIndexing::default()
                .set_tokenizer(TOKENIZER_NAME)
                .set_index_option(IndexRecordOption::WithFreqsAndPositions),
        );
        let title = builder.add_text_field("title", options.clone());
        let text = builder.add_text_field("text", options);
        let file_path = builder.add_text_field("file_path", STRING);
        Self {
            schema: builder.build(),
            chunk_id,
            chunk_hash,
            title,
            text,
            file_path,
        }
    }
}

fn compile_query(
    ast: UserInputAst,
    parser: &QueryParser,
    fields: &Fields,
    analyzer: &mut TextAnalyzer,
    title_boost: f32,
) -> Result<Box<dyn Query>> {
    match ast {
        UserInputAst::Clause(children) => {
            let clauses = children
                .into_iter()
                .map(|(occur, child)| {
                    Ok((
                        occur.unwrap_or(Occur::Must),
                        compile_query(child, parser, fields, analyzer, title_boost)?,
                    ))
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(Box::new(BooleanQuery::new(clauses)))
        }
        UserInputAst::Boost(child, boost) => Ok(Box::new(BoostQuery::new(
            compile_query(*child, parser, fields, analyzer, title_boost)?,
            boost.0 as f32,
        ))),
        UserInputAst::Leaf(leaf) => {
            if let UserInputLeaf::Literal(literal) = leaf.as_ref() {
                let searchable_fields = match literal.field_name.as_deref() {
                    None => Some(vec![fields.title, fields.text]),
                    Some("title") => Some(vec![fields.title]),
                    Some("text") => Some(vec![fields.text]),
                    _ => None,
                };
                if literal.delimiter == Delimiter::None
                    && literal.slop == 0
                    && !literal.prefix
                    && let Some(searchable_fields) = searchable_fields
                {
                    let mut stream = analyzer.token_stream(&literal.phrase);
                    let mut words = BTreeSet::new();
                    while stream.advance() {
                        words.insert(stream.token().text.clone());
                    }
                    if words.is_empty() {
                        return Err(bad_request("query literal has no searchable terms"));
                    }
                    let groups = words
                        .into_iter()
                        .map(|word| {
                            Box::new(BooleanQuery::union(
                                searchable_fields
                                    .iter()
                                    .map(|field| {
                                        let term = Box::new(TermQuery::new(
                                            Term::from_field_text(*field, &word),
                                            IndexRecordOption::WithFreqs,
                                        ))
                                            as Box<dyn Query>;
                                        if *field == fields.title {
                                            Box::new(BoostQuery::new(term, title_boost))
                                                as Box<dyn Query>
                                        } else {
                                            term
                                        }
                                    })
                                    .collect(),
                            )) as Box<dyn Query>
                        })
                        .collect();
                    return Ok(Box::new(BooleanQuery::intersection(groups)));
                }
            }
            parser
                .build_query_from_user_input_ast(UserInputAst::Leaf(leaf))
                .map_err(|e| bad_request(format!("invalid query: {e}")))
        }
    }
}

fn selected_paths(known: &BTreeSet<String>, requested: &[PathBuf]) -> Result<BTreeSet<String>> {
    let mut selected = BTreeSet::new();
    for path in requested {
        let mut normalized = PathBuf::new();
        for part in path.components() {
            match part {
                Component::Normal(name) => normalized.push(name),
                Component::CurDir => {}
                _ => {
                    return Err(bad_request(
                        "file scope must be a Vault-relative path without '..'",
                    ));
                }
            }
        }
        let text = path_text(&normalized)?;
        if text.is_empty() || !known.contains(text) {
            return Err(bad_request(format!(
                "file is not in the SQLite snapshot: {}",
                path.display()
            )));
        }
        selected.insert(text.to_owned());
    }
    Ok(selected)
}

fn register_analyzer(index: &Index) {
    index.tokenizers().register(TOKENIZER_NAME, analyzer());
}
fn analyzer() -> TextAnalyzer {
    TextAnalyzer::builder(JiebaTokenizer::default())
        .filter(WordFilter)
        .filter(LowerCaser)
        .build()
}

#[derive(Clone)]
struct WordFilter;
impl TokenFilter for WordFilter {
    type Tokenizer<T: Tokenizer> = WordTokenizer<T>;
    fn transform<T: Tokenizer>(self, tokenizer: T) -> Self::Tokenizer<T> {
        WordTokenizer(tokenizer)
    }
}
#[derive(Clone)]
struct WordTokenizer<T>(T);
impl<T: Tokenizer> Tokenizer for WordTokenizer<T> {
    type TokenStream<'a> = WordStream<T::TokenStream<'a>>;
    fn token_stream<'a>(&'a mut self, text: &'a str) -> Self::TokenStream<'a> {
        WordStream(self.0.token_stream(text))
    }
}
struct WordStream<T>(T);
impl<T: TokenStream> TokenStream for WordStream<T> {
    fn advance(&mut self) -> bool {
        while self.0.advance() {
            if self.0.token().text.chars().any(char::is_alphanumeric) {
                return true;
            }
        }
        false
    }
    fn token(&self) -> &Token {
        self.0.token()
    }
    fn token_mut(&mut self) -> &mut Token {
        self.0.token_mut()
    }
}

struct PendingGeneration {
    path: PathBuf,
    pointer: PathBuf,
    published: bool,
    receipt: Option<PathBuf>,
}

fn prepare_generation(directory: &Path, generation: &str) -> Result<PendingGeneration> {
    let path = directory.join(generation);
    fs::create_dir(&path)?;
    Ok(PendingGeneration {
        pointer: path.join("CURRENT.tmp"),
        path,
        published: false,
        receipt: None,
    })
}

// A pending record reserves one exact build path. Never scan or adopt other leftovers.
fn prepare_replay_generation(directory: &Path, generation: &str) -> Result<PendingGeneration> {
    let path = directory.join(generation);
    let receipt = directory.join(format!(".{generation}.build"));
    match fs::symlink_metadata(&receipt) {
        Ok(metadata) => {
            if !metadata.file_type().is_dir() || fs::read_dir(&receipt)?.next().is_some() {
                return Err(invalid(
                    "invalid pending build receipt; inspect the directory manually",
                ));
            }
            match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.file_type().is_dir() => fs::remove_dir_all(&path)?,
                Ok(_) => return Err(invalid("pending build path must be a regular directory")),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if fs::symlink_metadata(&path).is_ok() {
                return Err(invalid(
                    "pending build path already exists without its receipt",
                ));
            }
            // Atomic mkdir cannot leave a partially written ownership record on process exit.
            fs::create_dir(&receipt)?;
            sync_directory(directory)?;
        }
        Err(error) => return Err(error.into()),
    }
    let mut pending = prepare_generation(directory, generation)?;
    pending.receipt = Some(receipt);
    Ok(pending)
}

fn chunk_hash(stored: &StoredChunk) -> String {
    // Position and file revision come from SQLite; neither changes indexed content.
    let bytes = serde_json::to_vec(&(
        &stored.chunk.title,
        &stored.chunk.heading_path,
        &stored.chunk.text,
        &stored.chunk.file_path,
    ))
    .expect("serializing chunk content cannot fail");
    format!("{:x}", Sha256::digest(bytes))
}

fn validate_documents(
    searcher: &tantivy::Searcher,
    fields: &Fields,
    chunks: &[StoredChunk],
) -> Result<()> {
    let mut expected: HashMap<_, _> = chunks.iter().map(|c| (c.chunk_id, chunk_hash(c))).collect();
    for (segment, reader) in searcher.segment_readers().iter().enumerate() {
        for doc in reader.doc_ids_alive() {
            let document: TantivyDocument =
                searcher.doc(tantivy::DocAddress::new(segment as u32, doc))?;
            let id = document
                .get_first(fields.chunk_id)
                .and_then(|v| v.as_i64())
                .ok_or_else(|| invalid("index document has no chunk ID"))?;
            let hash = document
                .get_first(fields.chunk_hash)
                .and_then(|v| v.as_str());
            let expected_hash = expected
                .remove(&id)
                .ok_or_else(|| invalid("unexpected or duplicate indexed chunk ID"))?;
            if Some(expected_hash.as_str()) != hash {
                return Err(invalid(
                    "index chunk identity or content does not match SQLite",
                ));
            }
        }
    }
    if !expected.is_empty() {
        return Err(invalid("index is missing SQLite chunks"));
    }
    Ok(())
}

fn current_generation(directory: &Path) -> Result<Option<String>> {
    match fs::symlink_metadata(directory.join("CURRENT")) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
        Ok(metadata) if !metadata.file_type().is_file() => {
            return Err(invalid("CURRENT must be a regular file"));
        }
        _ => {}
    }
    let current = fs::read_to_string(directory.join("CURRENT"))?;
    let name = current.trim();
    if !valid_generation(name) {
        return Err(invalid("invalid CURRENT generation name"));
    }
    if !fs::symlink_metadata(directory.join(name))?
        .file_type()
        .is_dir()
    {
        return Err(invalid("current generation must be a regular directory"));
    }
    Ok(Some(name.to_owned()))
}

// Shared physical checks; callers separately verify the appropriate SQLite fingerprint.
fn open_generation(
    directory: &Path,
    fields: &Fields,
) -> Result<(Manifest, Index, tantivy::IndexReader)> {
    let manifest: Manifest = serde_json::from_slice(&fs::read(directory.join("snapshot.json"))?)?;
    if manifest.version != INDEX_VERSION
        || manifest.sqlite_schema != SCHEMA_VERSION
        || manifest.analyzer != ANALYZER_VERSION
    {
        return Err(invalid(
            "incompatible index or tokenizer version; run rebuild",
        ));
    }
    let index = Index::open_in_dir(directory)?;
    if index.schema() != fields.schema {
        return Err(invalid("incompatible index schema; run rebuild"));
    }
    register_analyzer(&index);
    let reader = index.reader()?;
    if reader.searcher().num_docs() != manifest.indexed_chunks as u64 {
        return Err(invalid(
            "index document count does not match its snapshot; run rebuild",
        ));
    }
    Ok((manifest, index, reader))
}

// Never remove this file: replacing it would let processes lock different file identities.
fn open_index_lock(directory: &Path) -> io::Result<File> {
    File::open(directory.join("READERS.lock"))
}

fn sync_directory(directory: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(directory)?.sync_all()?;
    Ok(())
}

impl Drop for PendingGeneration {
    fn drop(&mut self) {
        if !self.published {
            let _ = fs::remove_file(&self.pointer);
            let _ = fs::remove_dir_all(&self.path);
        }
        if let Some(receipt) = &self.receipt {
            let _ = fs::remove_dir(receipt);
        }
    }
}
fn valid_generation(name: &str) -> bool {
    name.starts_with("generation-")
        && name.len() > "generation-".len()
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
}
fn path_text(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| invalid("path is not valid UTF-8"))
}
fn bad_request(message: impl Into<String>) -> SearchError {
    SearchError::BadRequest(message.into())
}
fn invalid(message: impl Into<String>) -> SearchError {
    SearchError::Invalid(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, thread, time::Duration};
    struct Fixture {
        root: PathBuf,
        vault: PathBuf,
        db: PathBuf,
    }
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "fastervault-publish-{}-{}",
                std::process::id(),
                NEXT_GENERATION.fetch_add(1, Ordering::Relaxed)
            ));
            let vault = root.join("vault");
            fs::create_dir_all(&vault).unwrap();
            fs::write(vault.join("note.md"), "alpha").unwrap();
            Self {
                db: root.join("metadata.sqlite"),
                root,
                vault,
            }
        }
        fn store(&self) -> SqliteStore {
            let mut store = SqliteStore::open(&self.db).unwrap();
            store.import(&self.vault, &[]).unwrap();
            store
        }
        fn index(&self) -> SearchIndex {
            SearchIndex::new(&self.root.join("index"))
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn replay_accepts_already_published_target_and_rejects_same_count_wrong_ids() {
        let f = Fixture::new();
        let mut store = SqliteStore::open_service(
            &f.db,
            &fs::canonicalize(&f.vault).unwrap(),
            crate::ChunkingConfig::default(),
        )
        .unwrap();
        let index = f.index();
        store.import_pending(&f.vault, &[]).unwrap();
        let pending = store.pending().unwrap().unwrap();
        let first = index.apply_pending(&mut store, &pending).unwrap();
        let receipt = index
            .directory
            .join(format!(".{}.build", pending.generation()));
        fs::create_dir(&receipt).unwrap();
        let retry = index.apply_pending(&mut store, &pending).unwrap();
        assert!(!receipt.exists());
        assert_eq!(first.generation, retry.generation);
        assert!(store.has_pending().unwrap());
        store.clear_pending(&pending).unwrap();
        fs::write(f.vault.join("note.md"), "beta").unwrap();
        store.import_pending(&f.vault, &[]).unwrap();
        let pending = store.pending().unwrap().unwrap();
        assert!(pending.outcome.changes.before.is_some());
        let first = index.apply_pending(&mut store, &pending).unwrap();
        assert_eq!(
            first.generation,
            index
                .apply_pending(&mut store, &pending)
                .unwrap()
                .generation
        );
        let path = index.directory.join(&first.generation);
        let physical = Index::open_in_dir(&path).unwrap();
        register_analyzer(&physical);
        let fields = Fields::new();
        let mut writer = physical
            .writer_with_num_threads::<TantivyDocument>(1, 50_000_000)
            .unwrap();
        writer.delete_all_documents().unwrap();
        let mut wrong = TantivyDocument::default();
        wrong.add_i64(fields.chunk_id, 9999);
        wrong.add_text(fields.chunk_hash, "wrong");
        wrong.add_text(fields.text, "alpha");
        writer.add_document(wrong).unwrap();
        writer.commit().unwrap();
        drop(writer);
        assert!(index.apply_pending(&mut store, &pending).is_err());
        assert!(store.has_pending().unwrap());
    }

    #[test]
    fn replay_reclaims_only_its_reserved_build_and_preserves_unknown_files() {
        for partial in [false, true] {
            let f = Fixture::new();
            let mut store = SqliteStore::open_service(
                &f.db,
                &fs::canonicalize(&f.vault).unwrap(),
                crate::ChunkingConfig::default(),
            )
            .unwrap();
            let index = f.index();
            store.import_pending(&f.vault, &[]).unwrap();
            let pending = store.pending().unwrap().unwrap();
            fs::create_dir_all(&index.directory).unwrap();
            let generation = pending.generation();
            let receipt = index.directory.join(format!(".{generation}.build"));
            fs::create_dir(&receipt).unwrap();
            if partial {
                fs::create_dir(index.directory.join(&generation)).unwrap();
                fs::write(
                    index.directory.join(&generation).join("partial"),
                    "unfinished",
                )
                .unwrap();
            }
            fs::write(index.directory.join("user-data"), "keep").unwrap();
            assert!(index.apply_pending(&mut store, &pending).is_err());
            assert_eq!(
                fs::read_to_string(index.directory.join("user-data")).unwrap(),
                "keep"
            );
            fs::remove_file(index.directory.join("user-data")).unwrap();
            index.apply_pending(&mut store, &pending).unwrap();
            assert!(!index.directory.join(&generation).join("partial").exists());
            assert!(!receipt.exists());
        }
    }

    #[test]
    fn rebuild_replaces_only_previous_and_ignores_legacy_bookkeeping() {
        let f = Fixture::new();
        let mut store = f.store();
        let index = f.index();
        index.rebuild(&mut store).unwrap();
        assert!(!index.directory.join("INDEX_STATE.json").exists());
        let abandoned = index.directory.join("generation-abandoned");
        fs::create_dir(&abandoned).unwrap();
        fs::write(abandoned.join("partial"), "leftover").unwrap();
        fs::write(index.directory.join("INDEX_STATE.json"), "{broken").unwrap();
        for _ in 0..3 {
            let previous = current_generation(&index.directory).unwrap().unwrap();
            let summary = index.rebuild(&mut store).unwrap();
            assert!(!index.directory.join(previous).exists());
            assert!(
                !index
                    .directory
                    .join(summary.generation)
                    .join(".fastervault-generation")
                    .exists()
            );
            assert_eq!(index.search(&mut store, "alpha", 5, &[]).unwrap().len(), 1);
        }
        assert_eq!(
            fs::read_to_string(abandoned.join("partial")).unwrap(),
            "leftover"
        );
        assert_eq!(
            fs::read_to_string(index.directory.join("INDEX_STATE.json")).unwrap(),
            "{broken"
        );
    }

    #[test]
    fn publication_and_cleanup_wait_until_search_finishes() {
        let f = Fixture::new();
        let mut store = f.store();
        let index = f.index();
        let old = index.rebuild(&mut store).unwrap().generation;
        let timeout = Duration::from_secs(10);
        let (reading_tx, reading_rx) = mpsc::channel();
        let (finish_tx, finish_rx) = mpsc::channel();
        let (built_tx, built_rx) = mpsc::channel();
        let (published_tx, published_rx) = mpsc::channel();
        thread::scope(|scope| {
            let reader_index = &index;
            let db_path = &f.db;
            let search = scope.spawn(move || {
                let mut reader = SqliteStore::open_existing(db_path).unwrap();
                reader_index.search_with_hook(&mut reader, "alpha", 5, &[], || {
                    reading_tx.send(()).unwrap();
                    finish_rx.recv_timeout(timeout).unwrap();
                    Ok(())
                })
            });
            reading_rx.recv_timeout(timeout).unwrap();
            let probe = open_index_lock(&index.directory).unwrap();
            assert!(FileExt::try_lock_exclusive(&probe).is_err());
            let rebuild = scope.spawn(|| {
                let mut reader = SqliteStore::open_existing(&f.db).unwrap();
                let result = index.rebuild_with_hook(&mut reader, || {
                    built_tx.send(()).unwrap();
                    Ok(())
                });
                published_tx.send(()).unwrap();
                result
            });
            built_rx.recv_timeout(timeout).unwrap();
            assert!(matches!(
                published_rx.recv_timeout(Duration::from_millis(100)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            assert_eq!(
                fs::read_to_string(index.directory.join("CURRENT"))
                    .unwrap()
                    .trim(),
                old
            );
            assert!(index.directory.join(&old).exists());
            finish_tx.send(()).unwrap();
            assert_eq!(search.join().unwrap().unwrap().len(), 1);
            published_rx.recv_timeout(timeout).unwrap();
            let summary = rebuild.join().unwrap().unwrap();
            assert_ne!(summary.generation, old);
            assert!(!index.directory.join(&old).exists());
            assert_eq!(index.search(&mut store, "alpha", 5, &[]).unwrap().len(), 1);
        });
    }

    #[test]
    fn failed_search_releases_reader_lock() {
        let f = Fixture::new();
        let mut store = f.store();
        let index = f.index();
        index.rebuild(&mut store).unwrap();
        assert!(index.search(&mut store, "unknown:alpha", 5, &[]).is_err());
        let lock = open_index_lock(&index.directory).unwrap();
        FileExt::try_lock_exclusive(&lock).unwrap();
        drop(lock);
        index.rebuild(&mut store).unwrap();
    }

    #[test]
    fn invalid_current_cannot_be_searched_or_replaced() {
        let f = Fixture::new();
        let mut store = f.store();
        let index = f.index();
        let old = index.rebuild(&mut store).unwrap().generation;
        for name in ["../outside", "generation-missing", ""] {
            fs::write(index.directory.join("CURRENT"), name).unwrap();
            assert!(index.search(&mut store, "alpha", 5, &[]).is_err());
            assert!(index.rebuild(&mut store).is_err());
            assert!(index.directory.join(&old).exists());
        }
    }

    #[test]
    fn build_directory_collision_preserves_existing_data() {
        let f = Fixture::new();
        let index = f.index();
        let path = index.directory.join("generation-collision");
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("keep"), "keep").unwrap();
        assert!(prepare_generation(&index.directory, "generation-collision").is_err());
        assert_eq!(fs::read_to_string(path.join("keep")).unwrap(), "keep");
    }

    #[test]
    fn rebuilding_snapshot_does_not_require_vault_to_still_exist() {
        let f = Fixture::new();
        let mut store = f.store();
        fs::remove_dir_all(&f.vault).unwrap();
        let index = f.index();
        index.rebuild(&mut store).unwrap();
        assert_eq!(index.search(&mut store, "alpha", 5, &[]).unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn vault_index_paths_and_symlink_current_are_rejected() {
        let f = Fixture::new();
        let mut store = f.store();
        let alias = f.root.join("alias");
        std::os::unix::fs::symlink(&f.vault, &alias).unwrap();
        assert!(
            SearchIndex::new(&alias.join("index"))
                .rebuild(&mut store)
                .is_err()
        );
        assert!(!f.vault.join("index").exists());
        let index = f.index();
        let old = index.rebuild(&mut store).unwrap().generation;
        std::os::unix::fs::symlink(&f.vault, index.directory.join("generation-alias")).unwrap();
        fs::write(index.directory.join("CURRENT"), "generation-alias").unwrap();
        assert!(index.rebuild(&mut store).is_err());
        assert!(index.search(&mut store, "alpha", 5, &[]).is_err());
        assert!(index.directory.join(old).exists());
        assert_eq!(
            fs::read_to_string(f.vault.join("note.md")).unwrap(),
            "alpha"
        );
    }

    #[cfg(unix)]
    #[test]
    fn readonly_search_never_creates_coordination_files() {
        use std::os::unix::fs::PermissionsExt;
        let f = Fixture::new();
        let mut store = f.store();
        let index = f.index();
        index.rebuild(&mut store).unwrap();
        let current = fs::read(index.directory.join("CURRENT")).unwrap();
        fs::set_permissions(&index.directory, fs::Permissions::from_mode(0o500)).unwrap();
        let result = index.search(&mut store, "alpha", 5, &[]);
        fs::set_permissions(&index.directory, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(result.unwrap().len(), 1);
        assert_eq!(fs::read(index.directory.join("CURRENT")).unwrap(), current);
        fs::remove_file(index.directory.join("READERS.lock")).unwrap();
        assert!(index.search(&mut store, "alpha", 5, &[]).is_err());
        assert!(!index.directory.join("READERS.lock").exists());
    }

    #[cfg(unix)]
    #[test]
    fn removal_failure_keeps_new_index_without_retrying_the_leftover() {
        use std::os::unix::fs::PermissionsExt;
        let f = Fixture::new();
        let mut store = f.store();
        let index = f.index();
        let old = index.rebuild(&mut store).unwrap().generation;
        let blocked = index.directory.join(&old);
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o500)).unwrap();
        let result = index.rebuild(&mut store);
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(result.is_ok());
        let current = current_generation(&index.directory).unwrap().unwrap();
        assert_ne!(current, old);
        assert_eq!(index.search(&mut store, "alpha", 5, &[]).unwrap().len(), 1);
        index.rebuild(&mut store).unwrap();
        assert!(!index.directory.join(current).exists());
        assert!(blocked.exists());
    }

    #[test]
    fn unchanged_delta_keeps_generation_and_does_not_wait_for_readers() {
        let f = Fixture::new();
        let mut store = f.store();
        let index = f.index();
        let generation = index.rebuild(&mut store).unwrap().generation;
        let access = open_index_lock(&index.directory).unwrap();
        FileExt::lock_shared(&access).unwrap();
        let (tx, rx) = mpsc::channel();
        thread::scope(|scope| {
            let task = scope.spawn(|| {
                let delta = store.import_delta(&f.vault, &[]).unwrap();
                tx.send(index.apply_changes(&mut store, &delta.changes))
                    .unwrap();
            });
            let result = rx.recv_timeout(Duration::from_secs(10));
            drop(access);
            task.join().unwrap();
            assert_eq!(result.unwrap().unwrap().generation, generation);
        });
        assert_eq!(index.search(&mut store, "alpha", 5, &[]).unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_does_not_follow_generation_symlinks() {
        let f = Fixture::new();
        let mut store = f.store();
        let index = f.index();
        index.rebuild(&mut store).unwrap();
        let outside = f.root.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep"), "keep").unwrap();
        std::os::unix::fs::symlink(&outside, index.directory.join("generation-alias")).unwrap();
        index.rebuild(&mut store).unwrap();
        assert_eq!(fs::read_to_string(outside.join("keep")).unwrap(), "keep");
        assert!(index.directory.join("generation-alias").is_symlink());
    }

    #[test]
    fn failure_after_commit_preserves_current_and_cleans_unpublished_generation() {
        let f = Fixture::new();
        let mut store = f.store();
        let index = f.index();
        index.rebuild(&mut store).unwrap();
        let current = fs::read(index.directory.join("CURRENT")).unwrap();
        let result =
            index.rebuild_with_hook(&mut store, || Err(invalid("injected publish failure")));
        assert!(result.is_err());
        assert_eq!(fs::read(index.directory.join("CURRENT")).unwrap(), current);
        let generations = fs::read_dir(&index.directory)
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("generation-")
            })
            .count();
        assert_eq!(generations, 1);
        assert_eq!(index.search(&mut store, "alpha", 5, &[]).unwrap().len(), 1);
    }

    #[test]
    fn sqlite_change_during_build_is_not_published() {
        let f = Fixture::new();
        let mut store = f.store();
        let index = f.index();
        index.rebuild(&mut store).unwrap();
        let current = fs::read(index.directory.join("CURRENT")).unwrap();
        let result = index.rebuild_with_hook(&mut store, || {
            fs::write(f.vault.join("note.md"), "beta")?;
            let mut writer = SqliteStore::open(&f.db)?;
            writer.import(&f.vault, &[])?;
            Ok(())
        });
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("changed during rebuild")
        );
        assert_eq!(fs::read(index.directory.join("CURRENT")).unwrap(), current);
        assert!(index.search(&mut store, "alpha", 5, &[]).is_err());
        index.rebuild(&mut store).unwrap();
        assert_eq!(index.search(&mut store, "beta", 5, &[]).unwrap().len(), 1);
    }

    #[test]
    fn failed_first_build_has_no_current_and_cannot_be_searched() {
        let f = Fixture::new();
        let mut store = f.store();
        let index = f.index();
        assert!(
            index
                .rebuild_with_hook(&mut store, || Err(invalid("injected failure")))
                .is_err()
        );
        assert!(!index.directory.join("CURRENT").exists());
        assert!(index.search(&mut store, "alpha", 5, &[]).is_err());
        index.rebuild(&mut store).unwrap();
        assert_eq!(index.search(&mut store, "alpha", 5, &[]).unwrap().len(), 1);
    }
}

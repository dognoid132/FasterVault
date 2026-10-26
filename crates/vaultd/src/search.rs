use crate::{
    files::resolve_path as resolve_index_path,
    storage::{ReadSnapshot, SCHEMA_VERSION, SqliteStore, StoreError},
};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap},
    error::Error,
    fmt, fs,
    fs::{File, OpenOptions},
    io::{self, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
use tantivy::{
    Index, TantivyDocument, Term,
    collector::TopDocs,
    query::{BooleanQuery, BoostQuery, ConstScoreQuery, Occur, Query, QueryParser, TermQuery},
    query_grammar::{self, Delimiter, UserInputAst, UserInputLeaf},
    schema::{
        Field, IndexRecordOption, STORED, STRING, Schema, TextFieldIndexing, TextOptions, Value,
    },
    tokenizer::{LowerCaser, TextAnalyzer, Token, TokenFilter, TokenStream, Tokenizer},
};
use tantivy_jieba::JiebaTokenizer;
use vault_core::{RebuildSummary, SearchHit};

const INDEX_VERSION: u32 = 1;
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
            Self::Stale => write!(f, "index is stale or belongs to another Vault; run rebuild"),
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
}

const STATE_FILE: &str = "INDEX_STATE.json";
const GENERATION_OWNER: &str = ".fastervault-generation";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IndexState {
    version: u32,
    purpose: String,
    vault_root: String,
    generations: BTreeSet<String>,
}

impl IndexState {
    fn load(directory: &Path) -> Result<Self> {
        if !fs::symlink_metadata(directory.join(STATE_FILE))?
            .file_type()
            .is_file()
        {
            return Err(invalid("index state must be a regular file"));
        }
        let state: Self = serde_json::from_slice(&fs::read(directory.join(STATE_FILE))?)?;
        if state.version != 1
            || state.purpose != "fastervault-search"
            || !Path::new(&state.vault_root).is_absolute()
            || state.generations.iter().any(|name| !valid_generation(name))
        {
            return Err(invalid(
                "invalid or incompatible index state; use a new empty index directory",
            ));
        }
        Ok(state)
    }

    fn save(&self, directory: &Path) -> Result<()> {
        let temporary = directory.join(format!(
            "INDEX_STATE-{}-{}.tmp",
            std::process::id(),
            NEXT_GENERATION.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        let result = (|| {
            file.write_all(&serde_json::to_vec_pretty(self)?)?;
            file.sync_all()?;
            fs::rename(&temporary, directory.join(STATE_FILE))?;
            sync_directory(directory)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(temporary);
        }
        result
    }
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
        self.rebuild_with_hook(store, || Ok(()))
    }

    fn rebuild_with_hook(
        &self,
        store: &mut SqliteStore,
        after_build: impl FnOnce() -> Result<()>,
    ) -> Result<RebuildSummary> {
        // Release the initial read transaction before the expensive index build.
        let (vault_root, fingerprint, chunks) = {
            let snapshot = store.read_snapshot()?;
            (snapshot.vault_root, snapshot.fingerprint, snapshot.chunks)
        };
        let directory = resolve_index_path(&self.directory)?;
        if directory.starts_with(&vault_root) {
            return Err(invalid("index directory must be outside the Vault"));
        }
        // Refuse unknown data before even creating a coordination file.
        let initialize = match fs::read_dir(&directory) {
            Ok(mut entries) => {
                if directory.join(STATE_FILE).exists() {
                    false
                } else if entries.next().transpose()?.is_none() {
                    true
                } else {
                    return Err(invalid(
                        "unmanaged nonempty index directory; use a new empty directory",
                    ));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => true,
            Err(error) => return Err(error.into()),
        };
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

        let mut state = if directory.join(STATE_FILE).exists() {
            IndexState::load(&directory)?
        } else {
            if !initialize
                || fs::read_dir(&directory)?
                    .any(|entry| entry.map_or(true, |e| e.file_name() != "REBUILD.lock"))
            {
                return Err(invalid(
                    "unmanaged nonempty index directory; use a new empty directory",
                ));
            }
            let state = IndexState {
                version: 1,
                purpose: "fastervault-search".into(),
                vault_root: vault_root.clone(),
                generations: BTreeSet::new(),
            };
            state.save(&directory)?;
            state
        };
        if state.vault_root != vault_root {
            return Err(invalid("index belongs to another Vault"));
        }
        let _ = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join("READERS.lock"))?;

        let generation = format!(
            "generation-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|e| SearchError::Invalid(e.to_string()))?
                .as_nanos(),
            NEXT_GENERATION.fetch_add(1, Ordering::Relaxed)
        );
        let mut pending = prepare_generation(&directory, &mut state, &generation, || {})?;
        let path = &pending.path;
        let fields = Fields::new();
        let index = Index::create_in_dir(path, fields.schema.clone())?;
        register_analyzer(&index);
        let mut writer = index.writer_with_num_threads::<TantivyDocument>(1, 50_000_000)?;
        for stored in &chunks {
            let mut document = TantivyDocument::default();
            document.add_i64(fields.chunk_id, stored.chunk_id);
            document.add_i64(fields.revision, stored.revision);
            document.add_text(fields.title, stored.chunk.title.as_deref().unwrap_or(""));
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
        };
        let mut metadata = File::create(path.join("snapshot.json"))?;
        metadata.write_all(&serde_json::to_vec_pretty(&manifest)?)?;
        metadata.sync_all()?;
        let reader = index.reader()?;
        if reader.searcher().num_docs() != chunks.len() as u64 {
            return Err(invalid("built index has an unexpected document count"));
        }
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
        cleanup_generations(&directory, &generation, &mut state).map_err(|error| {
            invalid(format!(
                "index {generation} was published, but old index cleanup failed: {error}; run rebuild to retry cleanup"
            ))
        })?;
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
        let view = self.open_snapshot(store, after_lock)?;
        let snapshot = &view.snapshot;
        let index = &view.index;
        let fields = &view.fields;
        let searcher = view.reader.searcher();
        let paths = selected_paths(&snapshot.files, requested)?;
        let mut parser = QueryParser::for_index(index, vec![fields.title, fields.text]);
        parser.set_conjunction_by_default();
        let ast = query_grammar::parse_query(input)
            .map_err(|e| bad_request(format!("invalid query syntax: {e:?}")))?;
        // Validate the complete native grammar before adjusting ordinary literal semantics.
        parser
            .build_query_from_user_input_ast(ast.clone())
            .map_err(|e| bad_request(format!("invalid query: {e}")))?;
        let mut analyzer = analyzer();
        let mut query = compile_query(ast, &parser, fields, &mut analyzer)?;
        let mut terms = 0;
        query.query_terms(&mut |_, _| terms += 1);
        if terms == 0 {
            return Err(bad_request("query must contain searchable terms"));
        }
        if !paths.is_empty() {
            let filter = BooleanQuery::union(
                paths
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
        let by_id: HashMap<_, _> = snapshot
            .chunks
            .iter()
            .map(|stored| (stored.chunk_id, stored))
            .collect();
        let top = searcher.search(&query, &TopDocs::with_limit(limit).order_by_score())?;
        let mut hits = Vec::with_capacity(top.len());
        for (score, address) in top {
            let document: TantivyDocument = searcher.doc(address)?;
            let id = document
                .get_first(fields.chunk_id)
                .and_then(|v| v.as_i64())
                .ok_or_else(|| invalid("index document has no chunk ID"))?;
            let revision = document
                .get_first(fields.revision)
                .and_then(|v| v.as_i64())
                .ok_or_else(|| invalid("index document has no revision"))?;
            let stored = by_id
                .get(&id)
                .ok_or_else(|| invalid("indexed chunk is missing from SQLite"))?;
            if stored.revision != revision || !score.is_finite() {
                return Err(invalid("indexed revision or score is invalid"));
            }
            hits.push(SearchHit {
                score,
                stored: (*stored).clone(),
            });
        }
        Ok(hits)
    }
    /// Validates the same snapshot and index metadata used by search, without a fake query.
    pub fn is_ready(&self, store: &mut SqliteStore) -> Result<bool> {
        match self.open_snapshot(store, || Ok(())) {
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
        let generation = fs::read_to_string(self.directory.join("CURRENT"))?;
        let generation = generation.trim();
        if !valid_generation(generation) {
            return Err(invalid("invalid CURRENT generation name"));
        }
        let directory = self.directory.join(generation);
        if !fs::symlink_metadata(&directory)?.file_type().is_dir() {
            return Err(invalid("current generation must be a regular directory"));
        }
        let manifest: Manifest =
            serde_json::from_slice(&fs::read(directory.join("snapshot.json"))?)?;
        if manifest.version != INDEX_VERSION
            || manifest.sqlite_schema != SCHEMA_VERSION
            || manifest.analyzer != ANALYZER_VERSION
        {
            return Err(invalid(
                "incompatible index or tokenizer version; run rebuild",
            ));
        }
        let fields = Fields::new();
        let index = Index::open_in_dir(&directory)?;
        if index.schema() != fields.schema {
            return Err(invalid("incompatible index schema; run rebuild"));
        }
        register_analyzer(&index);
        let reader = index.reader()?;
        let searcher = reader.searcher();
        if searcher.num_docs() != manifest.indexed_chunks as u64 {
            return Err(invalid(
                "index document count does not match its snapshot; run rebuild",
            ));
        }
        drop(searcher);
        // A stale database must not hide a corrupt or incompatible physical index.
        let snapshot = store.read_snapshot()?;
        if manifest.vault_root != snapshot.vault_root {
            return Err(invalid(
                "index belongs to another Vault; use the correct index directory",
            ));
        }
        if manifest.fingerprint != snapshot.fingerprint {
            return Err(SearchError::Stale);
        }
        if manifest.indexed_chunks != snapshot.chunks.len() {
            return Err(invalid(
                "index document count does not match its snapshot; run rebuild",
            ));
        }
        Ok(ValidatedIndex {
            snapshot,
            fields,
            index,
            reader,
            _access_lock: access_lock,
        })
    }
}

// Fields drop in declaration order: release the file lock only after the index reader.
struct ValidatedIndex<'a> {
    snapshot: ReadSnapshot<'a>,
    fields: Fields,
    index: Index,
    reader: tantivy::IndexReader,
    _access_lock: File,
}

struct Fields {
    schema: Schema,
    chunk_id: Field,
    revision: Field,
    title: Field,
    text: Field,
    file_path: Field,
}
impl Fields {
    fn new() -> Self {
        let mut builder = Schema::builder();
        let chunk_id = builder.add_i64_field("chunk_id", STORED);
        let revision = builder.add_i64_field("revision", STORED);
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
            revision,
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
) -> Result<Box<dyn Query>> {
    match ast {
        UserInputAst::Clause(children) => {
            let clauses = children
                .into_iter()
                .map(|(occur, child)| {
                    Ok((
                        occur.unwrap_or(Occur::Must),
                        compile_query(child, parser, fields, analyzer)?,
                    ))
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(Box::new(BooleanQuery::new(clauses)))
        }
        UserInputAst::Boost(child, boost) => Ok(Box::new(BoostQuery::new(
            compile_query(*child, parser, fields, analyzer)?,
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
                                        Box::new(TermQuery::new(
                                            Term::from_field_text(*field, &word),
                                            IndexRecordOption::WithFreqs,
                                        )) as Box<dyn Query>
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
}

fn prepare_generation(
    directory: &Path,
    state: &mut IndexState,
    generation: &str,
    after_register: impl FnOnce(),
) -> Result<PendingGeneration> {
    let path = directory.join(generation);
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Ok(_) => return Err(invalid("generation path already exists; retry rebuild")),
        Err(error) => return Err(error.into()),
    }
    state.generations.insert(generation.into());
    state.save(directory)?;
    after_register();
    if let Err(error) = fs::create_dir(&path) {
        state.generations.remove(generation);
        state.save(directory)?;
        return Err(error.into());
    }
    let pending = PendingGeneration {
        pointer: path.join("CURRENT.tmp"),
        path,
        published: false,
    };
    let mut owner = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(pending.path.join(GENERATION_OWNER))?;
    owner.write_all(generation.as_bytes())?;
    owner.sync_all()?;
    sync_directory(&pending.path)?;
    Ok(pending)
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

// Called with both the rebuild and exclusive reader locks held. Also recovers crash leftovers.
fn cleanup_generations(directory: &Path, current: &str, state: &mut IndexState) -> Result<()> {
    // Persist CURRENT before removing its predecessor on filesystems that support directory sync.
    sync_directory(directory)?;
    let obsolete = state
        .generations
        .iter()
        .filter(|name| String::as_str(name) != current)
        .cloned()
        .collect::<Vec<_>>();
    for name in obsolete {
        let path = directory.join(&name);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_dir() => {
                let owner = path.join(GENERATION_OWNER);
                match fs::symlink_metadata(&owner) {
                    Ok(metadata)
                        if metadata.file_type().is_file()
                            && fs::read_to_string(&owner)? == name =>
                    {
                        fs::remove_dir_all(&path)?
                    }
                    // A crash between mkdir and writing the receipt can leave only an empty directory.
                    // Never recursively delete an unmarked directory, even if it was reserved in state.
                    Err(error) if error.kind() == io::ErrorKind::NotFound => fs::remove_dir(&path)?,
                    Ok(_) => {
                        return Err(invalid(format!(
                            "generation ownership receipt does not match: {name}"
                        )));
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Ok(_) => {
                return Err(invalid(format!(
                    "registered generation is not a regular directory: {name}"
                )));
            }
            Err(error) => return Err(error.into()),
        }
        state.generations.remove(&name);
    }
    sync_directory(directory)?;
    state.save(directory)?;
    Ok(())
}

impl Drop for PendingGeneration {
    fn drop(&mut self) {
        if !self.published {
            let _ = fs::remove_file(&self.pointer);
            let _ = fs::remove_dir_all(&self.path);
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
    fn rebuild_retains_only_current_and_recovers_crash_leftovers() {
        let f = Fixture::new();
        let mut store = f.store();
        let index = f.index();
        index.rebuild(&mut store).unwrap();
        let mut state = IndexState::load(&index.directory).unwrap();
        state.generations.insert("generation-abandoned".into());
        state.save(&index.directory).unwrap();
        let abandoned = index.directory.join("generation-abandoned");
        fs::create_dir(&abandoned).unwrap();
        fs::write(abandoned.join(GENERATION_OWNER), "generation-abandoned").unwrap();
        fs::write(abandoned.join("partial-index"), "partial").unwrap();
        let pointer = abandoned.join("CURRENT.tmp");
        fs::write(&pointer, "generation-abandoned").unwrap();
        let unrelated = index.directory.join("notes");
        fs::create_dir(&unrelated).unwrap();
        fs::write(unrelated.join("keep"), "keep").unwrap();
        fs::write(index.directory.join("CURRENT-user.tmp"), "keep").unwrap();
        for _ in 0..3 {
            let previous = fs::read_to_string(index.directory.join("CURRENT")).unwrap();
            let summary = index.rebuild(&mut store).unwrap();
            assert!(!index.directory.join(previous.trim()).exists());
            let remaining = fs::read_dir(&index.directory)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|name| valid_generation(name))
                .collect::<Vec<_>>();
            assert_eq!(remaining, vec![summary.generation]);
            assert_eq!(index.search(&mut store, "alpha", 5, &[]).unwrap().len(), 1);
        }
        assert!(!abandoned.exists());
        assert!(!pointer.exists());
        assert_eq!(fs::read_to_string(unrelated.join("keep")).unwrap(), "keep");
        assert!(index.directory.join("CURRENT-user.tmp").exists());
        assert!(index.directory.join("READERS.lock").exists());
        assert!(index.directory.join("REBUILD.lock").exists());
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
    fn cleanup_state_does_not_block_search_but_invalid_current_is_rejected() {
        let f = Fixture::new();
        let mut store = f.store();
        let index = f.index();
        let old = index.rebuild(&mut store).unwrap().generation;
        fs::write(index.directory.join(STATE_FILE), "{broken").unwrap();
        assert!(index.rebuild(&mut store).is_err());
        assert_eq!(index.search(&mut store, "alpha", 5, &[]).unwrap().len(), 1);
        assert_eq!(
            fs::read_to_string(index.directory.join(STATE_FILE)).unwrap(),
            "{broken"
        );
        assert!(index.directory.join(&old).exists());
        let state = IndexState {
            version: 1,
            purpose: "fastervault-search".into(),
            vault_root: fs::canonicalize(&f.vault).unwrap().to_str().unwrap().into(),
            generations: BTreeSet::new(),
        };
        state.save(&index.directory).unwrap();
        assert_eq!(index.search(&mut store, "alpha", 5, &[]).unwrap().len(), 1);
        fs::remove_file(index.directory.join(STATE_FILE)).unwrap();
        assert_eq!(index.search(&mut store, "alpha", 5, &[]).unwrap().len(), 1);
        assert!(!index.directory.join(STATE_FILE).exists());
        fs::write(index.directory.join("CURRENT"), "../outside").unwrap();
        assert!(index.search(&mut store, "alpha", 5, &[]).is_err());
        fs::write(index.directory.join("CURRENT"), "generation-user").unwrap();
        assert!(index.search(&mut store, "alpha", 5, &[]).is_err());
        assert!(index.directory.join(&old).exists());
    }

    #[test]
    fn missing_reservations_and_empty_pre_receipt_directories_are_recovered() {
        let f = Fixture::new();
        let mut store = f.store();
        let index = f.index();
        index.rebuild(&mut store).unwrap();
        let mut state = IndexState::load(&index.directory).unwrap();
        state
            .generations
            .extend(["generation-missing".into(), "generation-empty".into()]);
        state.save(&index.directory).unwrap();
        fs::create_dir(index.directory.join("generation-empty")).unwrap();
        let current = index.rebuild(&mut store).unwrap().generation;
        assert_eq!(
            IndexState::load(&index.directory).unwrap().generations,
            BTreeSet::from([current])
        );
        assert!(!index.directory.join("generation-empty").exists());
    }

    #[test]
    fn reserved_name_without_receipt_never_deletes_user_data() {
        let f = Fixture::new();
        let mut store = f.store();
        let index = f.index();
        index.rebuild(&mut store).unwrap();
        let mut state = IndexState::load(&index.directory).unwrap();
        state.generations.insert("generation-collision".into());
        state.save(&index.directory).unwrap();
        let collision = index.directory.join("generation-collision");
        fs::create_dir(&collision).unwrap();
        fs::write(collision.join("valuable.md"), "keep").unwrap();
        let error = index.rebuild(&mut store).unwrap_err().to_string();
        assert!(error.contains("was published"));
        assert_eq!(
            fs::read_to_string(collision.join("valuable.md")).unwrap(),
            "keep"
        );
        assert_eq!(index.search(&mut store, "alpha", 5, &[]).unwrap().len(), 1);
    }

    #[test]
    fn mkdir_collision_retracts_reservation_and_preserves_existing_data() {
        let f = Fixture::new();
        let mut store = f.store();
        let index = f.index();
        index.rebuild(&mut store).unwrap();
        let mut state = IndexState::load(&index.directory).unwrap();
        let path = index.directory.join("generation-collision");
        let result =
            prepare_generation(&index.directory, &mut state, "generation-collision", || {
                fs::create_dir(&path).unwrap();
                fs::write(path.join("valuable.md"), "keep").unwrap();
            });
        assert!(result.is_err());
        assert!(
            !IndexState::load(&index.directory)
                .unwrap()
                .generations
                .contains("generation-collision")
        );
        index.rebuild(&mut store).unwrap();
        assert_eq!(
            fs::read_to_string(path.join("valuable.md")).unwrap(),
            "keep"
        );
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
    fn symlink_into_vault_is_rejected_and_registered_symlink_is_not_followed() {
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
        index.rebuild(&mut store).unwrap();
        let mut state = IndexState::load(&index.directory).unwrap();
        state.generations.insert("generation-alias".into());
        state.save(&index.directory).unwrap();
        std::os::unix::fs::symlink(&f.vault, index.directory.join("generation-alias")).unwrap();
        assert!(
            index
                .rebuild(&mut store)
                .unwrap_err()
                .to_string()
                .contains("was published")
        );
        assert_eq!(
            fs::read_to_string(f.vault.join("note.md")).unwrap(),
            "alpha"
        );
        assert!(index.directory.join("generation-alias").is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn readonly_search_never_creates_coordination_files() {
        use std::os::unix::fs::PermissionsExt;
        let f = Fixture::new();
        let mut store = f.store();
        let index = f.index();
        index.rebuild(&mut store).unwrap();
        let state = fs::read(index.directory.join(STATE_FILE)).unwrap();
        fs::set_permissions(&index.directory, fs::Permissions::from_mode(0o500)).unwrap();
        let result = index.search(&mut store, "alpha", 5, &[]);
        fs::set_permissions(&index.directory, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(result.unwrap().len(), 1);
        assert_eq!(fs::read(index.directory.join(STATE_FILE)).unwrap(), state);
        fs::remove_file(index.directory.join("READERS.lock")).unwrap();
        assert!(index.search(&mut store, "alpha", 5, &[]).is_err());
        assert!(!index.directory.join("READERS.lock").exists());
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_failure_reports_publication_and_can_be_retried() {
        use std::os::unix::fs::PermissionsExt;
        let f = Fixture::new();
        let mut store = f.store();
        let index = f.index();
        let old = index.rebuild(&mut store).unwrap().generation;
        let mut state = IndexState::load(&index.directory).unwrap();
        state.generations.insert("generation-blocked".into());
        state.save(&index.directory).unwrap();
        let blocked = index.directory.join("generation-blocked");
        fs::create_dir(&blocked).unwrap();
        fs::write(blocked.join(GENERATION_OWNER), "generation-blocked").unwrap();
        fs::write(blocked.join("leftover"), "partial").unwrap();
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o500)).unwrap();
        let result = index.rebuild(&mut store);
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
        let error = result.unwrap_err().to_string();
        assert!(error.contains("was published"), "{error}");
        assert!(error.contains("cleanup failed"), "{error}");
        let current = fs::read_to_string(index.directory.join("CURRENT")).unwrap();
        assert_ne!(current.trim(), old);
        assert!(index.directory.join(current.trim()).is_dir());
        assert_eq!(index.search(&mut store, "alpha", 5, &[]).unwrap().len(), 1);
        index.rebuild(&mut store).unwrap();
        assert!(!blocked.exists());
        assert!(!index.directory.join(old).exists());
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
    }
}

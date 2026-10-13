use crate::storage::{SCHEMA_VERSION, SqliteStore, StoreError};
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
    query::{BooleanQuery, BoostQuery, Occur, Query, QueryParser, TermQuery},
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
}

impl fmt::Display for SearchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "index I/O: {e}"),
            Self::Storage(e) => write!(f, "{e}"),
            Self::Tantivy(e) => write!(f, "Tantivy: {e}"),
            Self::Json(e) => write!(f, "index metadata: {e}"),
            Self::Invalid(message) => write!(f, "{message}"),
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
            Self::Invalid(_) => None,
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
        fs::create_dir_all(&self.directory)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.directory.join("REBUILD.lock"))?;
        FileExt::try_lock_exclusive(&lock)
            .map_err(|error| SearchError::Invalid(format!("index rebuild is locked: {error}")))?;

        let generation = format!(
            "generation-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|e| SearchError::Invalid(e.to_string()))?
                .as_nanos(),
            NEXT_GENERATION.fetch_add(1, Ordering::Relaxed)
        );
        let path = self.directory.join(&generation);
        fs::create_dir(&path)?;
        let mut pending = PendingGeneration {
            path: path.clone(),
            pointer: self.directory.join(format!("CURRENT-{generation}.tmp")),
            published: false,
        };
        let fields = Fields::new();
        let index = Index::create_in_dir(&path, fields.schema.clone())?;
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
        // The private hook allows deterministic failure and concurrency regressions.
        after_build()?;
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
        fs::rename(&pending.pointer, self.directory.join("CURRENT"))?;
        pending.published = true;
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
        if !(1..=50).contains(&limit) {
            return Err(invalid("limit must be between 1 and 50"));
        }
        if input.trim().is_empty() {
            return Err(invalid("query must contain searchable terms"));
        }
        let generation = fs::read_to_string(self.directory.join("CURRENT"))
            .map_err(|e| invalid(format!("cannot read CURRENT; run rebuild first: {e}")))?;
        let generation = generation.trim();
        if !valid_generation(generation) {
            return Err(invalid("invalid CURRENT generation name"));
        }
        let directory = self.directory.join(generation);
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
        let snapshot = store.read_snapshot()?;
        if manifest.vault_root != snapshot.vault_root
            || manifest.fingerprint != snapshot.fingerprint
        {
            return Err(invalid(
                "index is stale or belongs to another Vault; run rebuild",
            ));
        }
        let paths = selected_paths(&snapshot.files, requested)?;
        let fields = Fields::new();
        let index = Index::open_in_dir(&directory)?;
        if index.schema() != fields.schema {
            return Err(invalid("incompatible index schema; run rebuild"));
        }
        register_analyzer(&index);
        let reader = index.reader()?;
        let searcher = reader.searcher();
        if searcher.num_docs() != manifest.indexed_chunks as u64
            || manifest.indexed_chunks != snapshot.chunks.len()
        {
            return Err(invalid(
                "index document count does not match its snapshot; run rebuild",
            ));
        }
        let mut parser = QueryParser::for_index(&index, vec![fields.title, fields.text]);
        parser.set_conjunction_by_default();
        let ast = query_grammar::parse_query(input)
            .map_err(|e| invalid(format!("invalid query syntax: {e:?}")))?;
        // Validate the complete native grammar before adjusting ordinary literal semantics.
        parser
            .build_query_from_user_input_ast(ast.clone())
            .map_err(|e| invalid(format!("invalid query: {e}")))?;
        let mut analyzer = analyzer();
        let mut query = compile_query(ast, &parser, &fields, &mut analyzer)?;
        let mut terms = 0;
        query.query_terms(&mut |_, _| terms += 1);
        if terms == 0 {
            return Err(invalid("query must contain searchable terms"));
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
            query = Box::new(BooleanQuery::intersection(vec![query, Box::new(filter)]));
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
                        return Err(invalid("query literal has no searchable terms"));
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
                .map_err(|e| invalid(format!("invalid query: {e}")))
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
                    return Err(invalid(
                        "file scope must be a Vault-relative path without '..'",
                    ));
                }
            }
        }
        let text = path_text(&normalized)?;
        if text.is_empty() || !known.contains(text) {
            return Err(invalid(format!(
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
fn invalid(message: impl Into<String>) -> SearchError {
    SearchError::Invalid(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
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

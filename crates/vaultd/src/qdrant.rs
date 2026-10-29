use crate::{
    ChunkingConfig,
    markdown::{title_text, token_count},
    retrieval::VectorField,
};
use async_trait::async_trait;
use qdrant_client::{
    Payload, Qdrant,
    qdrant::{
        CollectionInfo, Condition, CreateCollectionBuilder, CreateFieldIndexCollectionBuilder,
        DeletePointsBuilder, Distance, Document, FieldType, Filter, GetPointsBuilder,
        PayloadSchemaType, PointId, PointStruct, Query, QueryPointsBuilder, UpdateResult,
        UpdateStatus, UpsertPointsBuilder, VectorParamsBuilder, vectors_config,
    },
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    error::Error,
    fmt, fs,
    path::{Path, PathBuf},
    time::Duration,
};
use vault_core::StoredChunk;

pub const COLLECTION: &str = "fastervault_v3";
pub const EMBEDDING_MODEL: &str = "intfloat/multilingual-e5-small";
const VECTOR_SIZE: u64 = 384;
const BATCH_SIZE: usize = 64;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QdrantConfig {
    pub endpoint: String,
    pub api_key: String,
}

impl fmt::Debug for QdrantConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Neither parser diagnostics nor Debug may expose credentials, including malformed URLs.
        f.write_str("QdrantConfig { endpoint: [REDACTED], api_key: [REDACTED] }")
    }
}

impl QdrantConfig {
    pub fn load(path: &Path) -> Result<Self, QdrantError> {
        let text = fs::read_to_string(path).map_err(|_| failure("cannot read Qdrant config"))?;
        let config: Self =
            toml::from_str(&text).map_err(|_| failure("invalid Qdrant config TOML"))?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<(), QdrantError> {
        let valid = url::Url::parse(&self.endpoint).is_ok_and(|url| {
            url.scheme() == "https"
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && url.path() == "/"
        });
        if !valid || self.api_key.trim().is_empty() {
            return Err(failure(
                "Qdrant requires an HTTPS endpoint without credentials or URL parameters, and a nonempty api_key",
            ));
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct QdrantError(pub String);
impl fmt::Display for QdrantError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl Error for QdrantError {}
fn failure(message: &str) -> QdrantError {
    QdrantError(message.into())
}

// Preserve safe status categories for timeout/rate-limit reports, never SDK messages or metadata.
fn cloud_error(context: &str, error: qdrant_client::QdrantError) -> QdrantError {
    use qdrant_client::QdrantError as ClientError;
    match error {
        ClientError::ResponseError { status } => failure(&format!("{context} ({})", status.code())),
        ClientError::ResourceExhaustedError {
            retry_after_seconds,
            ..
        } => failure(&format!(
            "{context} (rate limited; retry after {retry_after_seconds}s)"
        )),
        _ => failure(context),
    }
}

/// Production uses Cloud; tests replace this interface without credentials or embeddings.
#[async_trait]
pub trait VectorStore: Send + Sync {
    /// Bind the adapter to SQLite's expected profile before any network work.
    /// Returns true for a new or empty collection, not proof of a complete upload.
    async fn ensure_ready(
        &self,
        vault: &Path,
        allow_create: bool,
        expected_profile: &str,
    ) -> Result<bool, QdrantError>;
    async fn apply(&self, upsert: &[StoredChunk], deleted: &[i64]) -> Result<(), QdrantError>;
    async fn verify(&self, current: &[StoredChunk], deleted: &[i64]) -> Result<(), QdrantError>;
    async fn search(
        &self,
        query: &str,
        field: VectorField,
        limit: usize,
        files: &[PathBuf],
    ) -> Result<Vec<(i64, f32)>, QdrantError>;
}

pub struct QdrantStore {
    client: Qdrant,
    collection: String,
    config: ChunkingConfig,
}
impl QdrantStore {
    pub fn new(config: &QdrantConfig) -> Result<Self, QdrantError> {
        Self::with_options(config, COLLECTION, ChunkingConfig::default())
    }

    pub fn with_options(
        config: &QdrantConfig,
        collection: &str,
        chunking: ChunkingConfig,
    ) -> Result<Self, QdrantError> {
        config.validate()?;
        chunking
            .validate()
            .map_err(|e| QdrantError(e.to_string()))?;
        if collection.is_empty()
            || !collection
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Err(failure("invalid collection name"));
        }
        let client = Qdrant::from_url(&config.endpoint)
            .api_key(config.api_key.as_str())
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(5))
            // Explicit startup validation below avoids the SDK logging raw connection errors.
            .skip_compatibility_check()
            .build()
            .map_err(|_| failure("cannot configure Qdrant client"))?;
        Ok(Self {
            client,
            collection: collection.to_owned(),
            config: chunking,
        })
    }
}

#[async_trait]
impl VectorStore for QdrantStore {
    async fn ensure_ready(
        &self,
        vault: &Path,
        allow_create: bool,
        expected_profile: &str,
    ) -> Result<bool, QdrantError> {
        if expected_profile != self.config.fingerprint() {
            return Err(failure(
                "vector adapter index profile does not match SQLite configuration",
            ));
        }
        let owner = format!("{:x}", Sha256::digest(vault.as_os_str().as_encoded_bytes()));
        let exists = self
            .client
            .collection_exists(&self.collection)
            .await
            .map_err(|_| {
                failure("cannot contact Qdrant; check endpoint, credentials and connectivity")
            })?;
        if !exists {
            if !allow_create {
                return Err(failure(
                    "Qdrant collection is missing; external deletion cannot be repaired by replaying a delta; initialize fresh storage",
                ));
            }
            let metadata: HashMap<String, serde_json::Value> = [
                ("fastervault_vault".into(), owner.clone().into()),
                ("fastervault_model".into(), EMBEDDING_MODEL.into()),
                (
                    "fastervault_profile".into(),
                    self.config.fingerprint().into(),
                ),
            ]
            .into_iter()
            .collect();
            self.client
                .create_collection(
                    CreateCollectionBuilder::new(&self.collection)
                        .vectors_config(qdrant_client::qdrant::VectorsConfig {
                            config: Some(vectors_config::Config::ParamsMap(
                                qdrant_client::qdrant::VectorParamsMap {
                                    map: [
                                        (
                                            "title".to_owned(),
                                            VectorParamsBuilder::new(VECTOR_SIZE, Distance::Cosine)
                                                .build(),
                                        ),
                                        (
                                            "body".to_owned(),
                                            VectorParamsBuilder::new(VECTOR_SIZE, Distance::Cosine)
                                                .build(),
                                        ),
                                    ]
                                    .into_iter()
                                    .collect::<HashMap<_, _>>(),
                                },
                            )),
                        })
                        .metadata(metadata),
                )
                .await
                .map_err(|_| failure("cannot create Qdrant collection"))?;
        }
        let info = self
            .client
            .collection_info(&self.collection)
            .await
            .map_err(|_| failure("cannot inspect Qdrant collection"))?
            .result
            .ok_or_else(|| failure("Qdrant returned no collection configuration"))?;
        validate_collection(&info, &owner)?;
        if info
            .config
            .as_ref()
            .and_then(|c| c.metadata.get("fastervault_profile"))
            .and_then(|v| v.as_str())
            .map(String::as_str)
            != Some(self.config.fingerprint().as_str())
        {
            return Err(failure(
                "Qdrant index profile mismatch; use a fresh dedicated collection",
            ));
        }
        match info.payload_schema.get("file_path") {
            Some(field) if field.data_type != PayloadSchemaType::Keyword as i32 => {
                return Err(failure("Qdrant file_path index must use keyword type"));
            }
            None => {
                let response = self
                    .client
                    .create_field_index(
                        CreateFieldIndexCollectionBuilder::new(
                            &self.collection,
                            "file_path",
                            FieldType::Keyword,
                        )
                        .wait(true),
                    )
                    .await
                    .map_err(|_| failure("cannot create Qdrant file_path index"))?;
                require_completed(response.result)?;
            }
            _ => {}
        }
        Ok(!exists || info.points_count == Some(0))
    }

    async fn apply(&self, upsert: &[StoredChunk], deleted: &[i64]) -> Result<(), QdrantError> {
        for batch in deleted.chunks(BATCH_SIZE) {
            let ids = batch
                .iter()
                .map(|id| point_id(*id).map(PointId::from))
                .collect::<Result<Vec<_>, _>>()?;
            let response = self
                .client
                .delete_points(
                    DeletePointsBuilder::new(&self.collection)
                        .points(ids)
                        .wait(true),
                )
                .await
                .map_err(|_| failure("Qdrant chunk deletion failed; index update is incomplete"))?;
            require_completed(response.result)?;
        }
        for batch in upsert.chunks(BATCH_SIZE) {
            let points = batch
                .iter()
                .map(|stored| encode_point_with_config(stored, &self.config))
                .collect::<Result<Vec<_>, _>>()?;
            let response = self
                .client
                .upsert_points(UpsertPointsBuilder::new(&self.collection, points).wait(true))
                .await
                .map_err(|_| {
                    failure("Qdrant embedding/upsert failed; index update is incomplete")
                })?;
            require_completed(response.result)?;
        }
        Ok(())
    }

    async fn verify(&self, current: &[StoredChunk], deleted: &[i64]) -> Result<(), QdrantError> {
        // Verify both vector shapes and minimal metadata, without retrieving source text.
        for batch in current.chunks(BATCH_SIZE) {
            let ids = batch
                .iter()
                .map(|c| point_id(c.chunk_id).map(PointId::from))
                .collect::<Result<Vec<_>, _>>()?;
            let response = self
                .client
                .get_points(
                    GetPointsBuilder::new(&self.collection, ids)
                        .with_payload(true)
                        .with_vectors(true),
                )
                .await
                .map_err(|_| failure("cannot verify Qdrant target points"))?;
            let mut expected: HashMap<_, _> = batch.iter().map(|c| (c.chunk_id, c)).collect();
            for point in response.result {
                validate_vectors(point.vectors.as_ref())?;
                let id = numeric_id(point.id)?;
                let path = expected
                    .remove(&id)
                    .ok_or_else(|| failure("Qdrant returned an unexpected or duplicate point"))?;
                if point
                    .payload
                    .get("file_path")
                    .and_then(|v| v.as_str())
                    .map(String::as_str)
                    != path.chunk.file_path.to_str()
                {
                    return Err(failure("Qdrant point has incorrect file_path metadata"));
                }
                let (_, expected_hash) = embedding_input(path, &self.config)?;
                if point
                    .payload
                    .get("embedding_hash")
                    .and_then(|v| v.as_str())
                    .map(String::as_str)
                    != Some(expected_hash.as_str())
                {
                    return Err(failure("Qdrant embedding input fingerprint mismatch"));
                }
            }
            if !expected.is_empty() {
                return Err(failure(
                    "Qdrant is missing expected chunks; external data loss requires fresh storage",
                ));
            }
        }
        for batch in deleted.chunks(BATCH_SIZE) {
            let ids = batch
                .iter()
                .map(|id| point_id(*id).map(PointId::from))
                .collect::<Result<Vec<_>, _>>()?;
            let response = self
                .client
                .get_points(
                    GetPointsBuilder::new(&self.collection, ids)
                        .with_payload(false)
                        .with_vectors(false),
                )
                .await
                .map_err(|_| failure("cannot verify deleted Qdrant points"))?;
            if !response.result.is_empty() {
                return Err(failure(
                    "Qdrant still contains deleted chunks; index update is incomplete",
                ));
            }
        }
        Ok(())
    }

    async fn search(
        &self,
        query: &str,
        field: VectorField,
        limit: usize,
        files: &[PathBuf],
    ) -> Result<Vec<(i64, f32)>, QdrantError> {
        if !(1..=200).contains(&limit) {
            return Err(failure("invalid vector candidate limit"));
        }
        if token_count(query, true).map_err(|e| QdrantError(e.to_string()))? > 512 {
            return Err(failure("query exceeds the E5 512-token input budget"));
        }
        let request = query_request(query, field, limit, files, &self.collection);
        self.client
            .query(request)
            .await
            .map_err(|error| cloud_error("Qdrant semantic search failed", error))?
            .result
            .into_iter()
            .map(|point| {
                let id = numeric_id(point.id)?;
                if !point.score.is_finite() {
                    return Err(failure("Qdrant returned an invalid score"));
                }
                Ok((id, point.score))
            })
            .collect()
    }
}

fn numeric_id(id: Option<PointId>) -> Result<i64, QdrantError> {
    id.and_then(|id| id.point_id_options)
        .and_then(|id| match id {
            qdrant_client::qdrant::point_id::PointIdOptions::Num(id) => i64::try_from(id).ok(),
            _ => None,
        })
        .filter(|id| *id > 0)
        .ok_or_else(|| failure("Qdrant returned an invalid chunk ID"))
}

fn validate_collection(info: &CollectionInfo, owner: &str) -> Result<(), QdrantError> {
    let config = info
        .config
        .as_ref()
        .ok_or_else(|| failure("missing Qdrant collection config"))?;
    let params = config
        .params
        .as_ref()
        .ok_or_else(|| failure("missing Qdrant vector config"))?;
    let vector = params
        .vectors_config
        .as_ref()
        .and_then(|v| v.config.as_ref());
    if !matches!(vector, Some(vectors_config::Config::ParamsMap(map))
        if map.map.len() == 2 && ["title", "body"].iter().all(|name| map.map.get(*name).is_some_and(|p| p.size == VECTOR_SIZE && p.distance == Distance::Cosine as i32 && p.multivector_config.is_none())))
    {
        return Err(failure(
            "incompatible Qdrant collection: expected title/body 384-dimensional Cosine vectors",
        ));
    }
    if config
        .metadata
        .get("fastervault_vault")
        .and_then(|v| v.as_str())
        .map(String::as_str)
        != Some(owner)
        || config
            .metadata
            .get("fastervault_model")
            .and_then(|v| v.as_str())
            .map(String::as_str)
            != Some(EMBEDDING_MODEL)
    {
        return Err(failure(
            "Qdrant collection belongs to another Vault or embedding model; use a dedicated empty cluster",
        ));
    }
    Ok(())
}

fn point_id(id: i64) -> Result<u64, QdrantError> {
    u64::try_from(id)
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| failure("invalid SQLite chunk ID"))
}
fn embedding_input(
    stored: &StoredChunk,
    config: &ChunkingConfig,
) -> Result<(String, String), QdrantError> {
    let title = title_text(&stored.chunk, config).map_err(|e| QdrantError(e.to_string()))?;
    let hash = format!(
        "{:x}",
        Sha256::digest(
            serde_json::to_vec(&(config.fingerprint(), &title, &stored.chunk.text))
                .map_err(|_| failure("cannot hash embedding input"))?
        )
    );
    Ok((title, hash))
}

fn encode_point_with_config(
    stored: &StoredChunk,
    config: &ChunkingConfig,
) -> Result<PointStruct, QdrantError> {
    if token_count(&stored.chunk.text, false).map_err(|e| QdrantError(e.to_string()))?
        > config.max_tokens
    {
        return Err(failure("chunk exceeds its embedding token budget"));
    }
    let (title, hash) = embedding_input(stored, config)?;
    let payload = Payload::try_from(
        serde_json::json!({"file_path":stored.chunk.file_path,"embedding_hash":hash}),
    )
    .map_err(|_| failure("cannot encode Qdrant payload"))?;
    let vectors: HashMap<String, Document> = [
        (
            "title".into(),
            Document {
                text: title,
                model: EMBEDDING_MODEL.into(),
                ..Default::default()
            },
        ),
        (
            "body".into(),
            Document {
                text: stored.chunk.text.clone(),
                model: EMBEDDING_MODEL.into(),
                ..Default::default()
            },
        ),
    ]
    .into_iter()
    .collect();
    Ok(PointStruct::new(
        point_id(stored.chunk_id)?,
        vectors,
        payload,
    ))
}

fn query_request(
    query: &str,
    field: VectorField,
    limit: usize,
    files: &[PathBuf],
    collection: &str,
) -> QueryPointsBuilder {
    let mut request = QueryPointsBuilder::new(collection)
        .using(field.name())
        .query(Query::new_nearest(Document {
            text: query.into(),
            model: EMBEDDING_MODEL.into(),
            ..Default::default()
        }))
        .limit(limit as u64)
        .with_payload(false);
    if !files.is_empty() {
        request = request.filter(Filter::should(files.iter().map(|path| {
            Condition::matches("file_path", path.to_string_lossy().into_owned())
        })));
    }
    request
}

#[allow(deprecated)]
fn validate_vectors(
    vectors: Option<&qdrant_client::qdrant::VectorsOutput>,
) -> Result<(), QdrantError> {
    use qdrant_client::qdrant::{vector_output::Vector, vectors_output::VectorsOptions};
    let Some(VectorsOptions::Vectors(named)) = vectors.and_then(|v| v.vectors_options.as_ref())
    else {
        return Err(failure("Qdrant point has no named vectors"));
    };
    if named.vectors.len() != 2
        || !["title", "body"].iter().all(|name| {
            named.vectors.get(*name).is_some_and(|v| {
                let values = match v.vector.as_ref() {
                    Some(Vector::Dense(dense)) => &dense.data,
                    None if v.indices.is_none() && v.vectors_count.is_none() => &v.data,
                    _ => return false,
                };
                values.len() == VECTOR_SIZE as usize && values.iter().all(|x| x.is_finite())
            })
        })
    {
        return Err(failure(
            "Qdrant point has incomplete or invalid named vectors",
        ));
    }
    Ok(())
}

fn require_completed(result: Option<UpdateResult>) -> Result<(), QdrantError> {
    if result.is_some_and(|result| result.status == UpdateStatus::Completed as i32) {
        Ok(())
    } else {
        Err(failure(
            "Qdrant did not complete the update; index state may be incomplete",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use qdrant_client::qdrant::{CollectionConfig, CollectionParams, VectorParams, VectorsConfig};

    #[tokio::test]
    async fn adapter_rejects_a_different_sqlite_profile_before_connecting() {
        let store = QdrantStore::new(&QdrantConfig {
            endpoint: "https://127.0.0.1:1".into(),
            api_key: "SENTINEL_SECRET".into(),
        })
        .unwrap();
        let expected = ChunkingConfig {
            max_tokens: 256,
            ..Default::default()
        }
        .fingerprint();
        let error = store
            .ensure_ready(Path::new("vault"), true, &expected)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("does not match SQLite"));
        assert!(!error.to_string().contains("SENTINEL_SECRET"));
    }

    #[test]
    fn document_requests_use_same_model_and_minimal_payload_with_or_scope() {
        let stored = StoredChunk {
            chunk_id: 7,
            file_id: 1,
            revision: 1,
            chunk: vault_core::NoteChunk {
                heading_path: Vec::new(),
                file_path: "中文.md".into(),
                title: Some("标题".into()),
                text: "中文 original".into(),
                start_byte: 0,
                end_byte: 16,
                start_line: 1,
                end_line: 1,
            },
        };
        let point = encode_point_with_config(&stored, &ChunkingConfig::default()).unwrap();
        let qdrant_client::qdrant::vectors::VectorsOptions::Vectors(vectors) =
            point.vectors.unwrap().vectors_options.unwrap()
        else {
            panic!("expected named vectors")
        };
        assert_eq!(vectors.vectors.len(), 2);
        for name in ["title", "body"] {
            let qdrant_client::qdrant::vector::Vector::Document(document) =
                vectors.vectors[name].vector.clone().unwrap()
            else {
                panic!("expected Cloud Document")
            };
            assert_eq!(document.model, EMBEDDING_MODEL);
            if name == "body" {
                assert_eq!(document.text, "中文 original");
            }
        }
        assert_eq!(point.payload.len(), 2);
        assert_eq!(point.payload["file_path"].as_str().unwrap(), "中文.md");
        // Keep the existing W09 fingerprint: this cleanup must not require a rebuild.
        assert_eq!(
            point.payload["embedding_hash"].as_str().unwrap(),
            "520f3151efafe19533f7bb72256b6c11db18ff975618da32c9fb7cf77571626f"
        );
        let request: qdrant_client::qdrant::QueryPoints = query_request(
            "意思相近",
            VectorField::Title,
            5,
            &["a.md".into(), "b.md".into()],
            COLLECTION,
        )
        .build();
        assert_eq!(request.using.as_deref(), Some("title"));
        let filter = request.filter.as_ref().unwrap();
        assert_eq!(filter.should.len(), 2);
        assert!(filter.must.is_empty());
        assert_eq!(request.limit, Some(5));
        let qdrant_client::qdrant::query::Variant::Nearest(input) =
            request.query.unwrap().variant.unwrap()
        else {
            panic!("expected nearest query")
        };
        let qdrant_client::qdrant::vector_input::Variant::Document(document) =
            input.variant.unwrap()
        else {
            panic!("expected Cloud query Document")
        };
        assert_eq!(document.model, EMBEDDING_MODEL);
        assert_eq!(document.text, "意思相近");
        assert!(point_id(-1).is_err());
        assert!(point_id(0).is_err());
    }

    fn compatible_info() -> CollectionInfo {
        CollectionInfo {
            config: Some(CollectionConfig {
                params: Some(CollectionParams {
                    vectors_config: Some(VectorsConfig {
                        config: Some(vectors_config::Config::ParamsMap(
                            qdrant_client::qdrant::VectorParamsMap {
                                map: ["title", "body"]
                                    .into_iter()
                                    .map(|name| {
                                        (
                                            name.to_owned(),
                                            VectorParams {
                                                size: VECTOR_SIZE,
                                                distance: Distance::Cosine as i32,
                                                ..Default::default()
                                            },
                                        )
                                    })
                                    .collect(),
                            },
                        )),
                    }),
                    ..Default::default()
                }),
                metadata: [
                    ("fastervault_vault".into(), "owner".into()),
                    ("fastervault_model".into(), EMBEDDING_MODEL.into()),
                ]
                .into_iter()
                .collect(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }
    #[test]
    fn collection_checks_dimension_distance_owner_and_model() {
        let info = compatible_info();
        validate_collection(&info, "owner").unwrap();
        assert!(validate_collection(&info, "other").is_err());
        for (size, distance) in [(1024, Distance::Cosine), (384, Distance::Dot)] {
            let mut info = compatible_info();
            info.config
                .as_mut()
                .unwrap()
                .params
                .as_mut()
                .unwrap()
                .vectors_config = Some(VectorsConfig {
                config: Some(vectors_config::Config::Params(VectorParams {
                    size,
                    distance: distance as i32,
                    ..Default::default()
                })),
            });
            assert!(validate_collection(&info, "owner").is_err());
        }
        let mut info = compatible_info();
        info.config
            .as_mut()
            .unwrap()
            .metadata
            .remove("fastervault_model");
        assert!(validate_collection(&info, "owner").is_err());
    }
    #[test]
    fn acknowledged_timeout_or_missing_update_is_not_success() {
        require_completed(Some(UpdateResult {
            status: UpdateStatus::Completed as i32,
            ..Default::default()
        }))
        .unwrap();
        for status in [
            UpdateStatus::Acknowledged,
            UpdateStatus::ClockRejected,
            UpdateStatus::WaitTimeout,
        ] {
            assert!(
                require_completed(Some(UpdateResult {
                    status: status as i32,
                    ..Default::default()
                }))
                .is_err()
            );
        }
        assert!(require_completed(None).is_err());
    }
    #[test]
    fn config_rejects_insecure_or_credential_bearing_urls_and_redacts_debug() {
        for endpoint in [
            "http://example.com",
            "https://key@example.com",
            "https://example.com?key=secret",
            "https://example.com/path",
            "bad",
        ] {
            let config = QdrantConfig {
                endpoint: endpoint.into(),
                api_key: "SECRET".into(),
            };
            assert!(config.validate().is_err());
            assert!(!format!("{config:?}").contains("SECRET"));
            assert!(!format!("{config:?}").contains(endpoint));
        }
        QdrantConfig {
            endpoint: "https://example.com:6334".into(),
            api_key: "test".into(),
        }
        .validate()
        .unwrap();
    }
}

#[cfg(test)]
mod vector_tests {
    use super::*;
    use qdrant_client::qdrant::{
        DenseVector, NamedVectorsOutput, VectorOutput, VectorsOutput, vector_output, vectors_output,
    };
    #[test]
    fn verification_requires_exactly_two_finite_dense_vectors_with_expected_dimensions() {
        let dense = |size| VectorOutput {
            vector: Some(vector_output::Vector::Dense(DenseVector {
                data: vec![0.1; size],
            })),
            ..Default::default()
        };
        let mut named = NamedVectorsOutput {
            vectors: [("title".into(), dense(384)), ("body".into(), dense(384))]
                .into_iter()
                .collect(),
        };
        let wrap = |named| VectorsOutput {
            vectors_options: Some(vectors_output::VectorsOptions::Vectors(named)),
        };
        assert!(validate_vectors(Some(&wrap(named.clone()))).is_ok());
        named.vectors.remove("title");
        assert!(validate_vectors(Some(&wrap(named.clone()))).is_err());
        named.vectors.insert("title".into(), dense(383));
        assert!(validate_vectors(Some(&wrap(named.clone()))).is_err());
        let mut bad = dense(384);
        let Some(vector_output::Vector::Dense(vector)) = bad.vector.as_mut() else {
            unreachable!()
        };
        vector.data[0] = f32::NAN;
        named.vectors.insert("title".into(), bad);
        assert!(validate_vectors(Some(&wrap(named))).is_err());
        assert!(validate_vectors(None).is_err());
    }
}

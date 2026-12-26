// @req PLAY-15 — GenesisBlockDB owns the relational catalog and settings.
// @req PLAY-17 — Cache settings and eviction metadata stay in GenesisBlockDB.
// @req PLAY-20 — Genesis graph/vector indexes are derived from this catalog.
// @tested apps/play-desktop/src-tauri/src/library.rs — legacy migration and catalog paths
use crate::library::{Library, Track, MAX_TRACKS};
use genesis_block_native::{
    OpenOptions, RelationalColumn, RelationalColumnType, RelationalIndex, RelationalMutationBatch,
    RelationalMutationKind, RelationalQuery, RelationalRowMutation, RelationalSchemaPackage,
    RelationalTable, Storage,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions as FsOpenOptions},
    io::copy,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

#[cfg(test)]
use std::cell::Cell;

const LEGACY_FILE: &str = "library-v1.json";
const NAMESPACE: &str = "lalin_play";
const SCHEMA_VERSION: u32 = 3;
const RELATIONAL_QUERY_PAGE_SIZE: u32 = 1000;
const MAX_CACHE_QUOTA: u64 = 100 * 1024 * 1024 * 1024;
const DEFAULT_CACHE_QUOTA: u64 = 2 * 1024 * 1024 * 1024;
const TRACK_COLUMNS: &[&str] = &[
    "id",
    "media_path",
    "title",
    "artist",
    "album",
    "duration",
    "kind",
    "source_kind",
    "storage_kind",
    "source_path",
    "content_hash",
    "favorite",
    "play_count",
    "last_played_at",
    "publication_id",
    "publication_plan_digest",
    "publication_state",
    "publication_row_digest",
];
static DATABASES: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<Storage>>>>> = OnceLock::new();

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PublicationFailpoint {
    AfterGenesisReadbackBeforeReceipt,
}

#[cfg(test)]
thread_local! {
    static NEXT_PUBLICATION_FAILPOINT: Cell<Option<PublicationFailpoint>> = const { Cell::new(None) };
}

#[cfg(test)]
fn inject_publication_failpoint(failpoint: PublicationFailpoint) {
    NEXT_PUBLICATION_FAILPOINT.with(|slot| slot.set(Some(failpoint)));
}

#[cfg(test)]
fn trip_publication_failpoint(failpoint: PublicationFailpoint) -> Result<(), String> {
    NEXT_PUBLICATION_FAILPOINT.with(|slot| {
        if slot.get() == Some(failpoint) {
            slot.set(None);
            Err("INJECTED_AFTER_GENESIS_READBACK_BEFORE_RECEIPT".into())
        } else {
            Ok(())
        }
    })
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct YoutubeLink {
    pub id: String,
    pub url: String,
    pub title: String,
    pub added_at: i64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheSettings {
    pub enabled: bool,
    pub quota_bytes: u64,
    pub used_bytes: u64,
    pub authorized_sources: u32,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DamagedTrack {
    pub id: String,
    pub title: String,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub content_hash: String,
    pub ext: String,
    pub reason: String,
    pub source_path: Option<String>,
}

struct ManagedRecoveryCandidate {
    track: Track,
    damaged: DamagedTrack,
    prepared: crate::local_media_store::PreparedPublicationV1,
    object_path: PathBuf,
}

fn databases() -> &'static Mutex<HashMap<PathBuf, Arc<Mutex<Storage>>>> {
    DATABASES.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
pub(crate) fn forget_database(directory: &Path) {
    let root = fs::canonicalize(directory.join("genesis-play")).unwrap();
    databases().lock().unwrap().remove(&root);
}

pub fn open_database(directory: &Path) -> Result<Arc<Mutex<Storage>>, String> {
    fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    crate::local_media_store::remember_library_directory(directory)?;
    let root = directory.join("genesis-play");
    fs::create_dir_all(&root).map_err(|error| error.to_string())?;
    let root = fs::canonicalize(root).map_err(|error| error.to_string())?;
    let mut opened = databases().lock().map_err(|error| error.to_string())?;
    if let Some(database) = opened.get(&root) {
        return Ok(Arc::clone(database));
    }
    let storage = Storage::open(OpenOptions {
        path: root.to_string_lossy().to_string(),
        page_cache_mb: Some(32),
        read_only: Some(false),
        vector_dim: Some(256),
        retention: Some("frontier_only".into()),
    })
    .map_err(|error| format!("เปิด GenesisBlockDB ไม่สำเร็จ: {error}"))?;
    let registered = storage
        .get_relational_schema(NAMESPACE)
        .map_err(|error| format!("อ่าน schema ของ Lalin Play ไม่สำเร็จ: {error}"))?;
    match registered.map(|package| package.schema_version) {
        None => {
            storage
                .register_relational_schema(schema_package_v1())
                .map_err(|error| format!("ลงทะเบียน schema รุ่นแรกของ Lalin Play ไม่สำเร็จ: {error}"))?;
            storage
                .register_relational_schema(schema_package_v2())
                .map_err(|error| format!("อัปเกรด schema ของ Lalin Play ไม่สำเร็จ: {error}"))?;
            storage
                .register_relational_schema(schema_package())
                .map_err(|error| format!("อัปเกรด schema ของ Lalin Play ไม่สำเร็จ: {error}"))?;
        }
        Some(1) => {
            storage
                .register_relational_schema(schema_package_v2())
                .map_err(|error| format!("อัปเกรด schema ของ Lalin Play ไม่สำเร็จ: {error}"))?;
            storage
                .register_relational_schema(schema_package())
                .map_err(|error| format!("อัปเกรด schema ของ Lalin Play ไม่สำเร็จ: {error}"))?;
        }
        Some(2) | Some(SCHEMA_VERSION) => {
            storage
                .register_relational_schema(schema_package())
                .map_err(|error| format!("อัปเกรด schema ของ Lalin Play ไม่สำเร็จ: {error}"))?;
        }
        Some(version) => return Err(format!("schema ของ Lalin Play รุ่น {version} ไม่รองรับ")),
    }
    let database = Arc::new(Mutex::new(storage));
    opened.insert(root, Arc::clone(&database));
    Ok(database)
}

fn column(name: &str, column_type: RelationalColumnType, nullable: bool) -> RelationalColumn {
    RelationalColumn {
        name: name.into(),
        column_type,
        nullable,
        default: None,
    }
}

fn table(
    name: &str,
    columns: Vec<RelationalColumn>,
    indexes: Vec<RelationalIndex>,
) -> RelationalTable {
    RelationalTable {
        name: name.into(),
        columns,
        primary_key: vec!["id".into()],
        foreign_keys: vec![],
        indexes,
    }
}

fn index(name: &str, columns: &[&str], unique: bool) -> RelationalIndex {
    RelationalIndex {
        name: name.into(),
        columns: columns.iter().map(|column| (*column).into()).collect(),
        unique,
    }
}

fn schema_package_v1() -> RelationalSchemaPackage {
    schema_package_for_version(1)
}

fn schema_package_v2() -> RelationalSchemaPackage {
    schema_package_for_version(2)
}

fn schema_package() -> RelationalSchemaPackage {
    schema_package_for_version(SCHEMA_VERSION)
}

fn schema_package_for_version(version: u32) -> RelationalSchemaPackage {
    use RelationalColumnType::{Boolean, Integer, Real, Text};
    let mut track_columns = vec![
        column("id", Text, false),
        column("media_path", Text, false),
        column("title", Text, false),
        column("artist", Text, true),
        column("album", Text, true),
        column("duration", Real, true),
        column("kind", Text, false),
        column("source_kind", Text, false),
        column("storage_kind", Text, false),
        column("source_path", Text, true),
        column("content_hash", Text, true),
        column("favorite", Boolean, false),
        column("play_count", Integer, false),
        column("last_played_at", Integer, true),
    ];
    let mut track_indexes = vec![
        index("tracks_hash_idx", &["content_hash"], false),
        index("tracks_last_played_idx", &["last_played_at"], false),
    ];
    if version >= 2 {
        track_columns.extend([
            column("publication_id", Text, true),
            column("publication_plan_digest", Text, true),
            column("publication_state", Text, true),
            column("publication_row_digest", Text, true),
        ]);
        track_indexes.push(index("tracks_publication_idx", &["publication_id"], false));
    }
    let mut tables = vec![
        table("tracks", track_columns, track_indexes),
        table(
            "play_history",
            vec![
                column("id", Text, false),
                column("track_id", Text, false),
                column("played_at", Integer, false),
            ],
            vec![index(
                "history_track_time_idx",
                &["track_id", "played_at"],
                false,
            )],
        ),
        table(
            "youtube_links",
            vec![
                column("id", Text, false),
                column("url", Text, false),
                column("title", Text, false),
                column("added_at", Integer, false),
            ],
            vec![index("youtube_url_idx", &["url"], true)],
        ),
        table(
            "cache_entries",
            vec![
                column("id", Text, false),
                column("relative_path", Text, false),
                column("size_bytes", Integer, false),
                column("last_accessed_at", Integer, false),
                column("pinned", Boolean, false),
                column("source_kind", Text, false),
            ],
            vec![index(
                "cache_lru_idx",
                &["pinned", "last_accessed_at"],
                false,
            )],
        ),
        table(
            "settings",
            vec![column("id", Text, false), column("value", Text, false)],
            vec![],
        ),
    ];
    if version >= 3 {
        tables.push(table(
            "track_retirements",
            vec![
                column("id", Text, false),
                column("track_id", Text, false),
                column("content_hash", Text, true),
                column("retired_at", Integer, false),
            ],
            vec![index("track_retirement_track_idx", &["track_id"], false)],
        ));
    }
    RelationalSchemaPackage {
        namespace: NAMESPACE.into(),
        schema_version: version,
        previous_version: if version == 1 {
            None
        } else {
            Some(version - 1)
        },
        package_id: format!("00000000-0000-4000-8000-00000000000{version}"),
        schema_hash: String::new(),
        tables,
        named_queries: vec![],
    }
}

fn query_rows(
    database: &Storage,
    table: &str,
    columns: &[&str],
    filters: Vec<genesis_block_native::RelationalFilter>,
    limit: u32,
) -> Result<Vec<Value>, String> {
    if limit == 0 {
        return Err("relational query limit must be positive".into());
    }
    if limit <= RELATIONAL_QUERY_PAGE_SIZE {
        return query_rows_at_offset(database, table, columns, filters, limit, 0);
    }

    let mut rows = Vec::new();
    let mut offset = 0u32;
    while rows.len() < limit as usize {
        let page_limit =
            (limit as usize - rows.len()).min(RELATIONAL_QUERY_PAGE_SIZE as usize) as u32;
        let page = query_rows_at_offset(
            database,
            table,
            columns,
            filters.clone(),
            page_limit,
            offset,
        )?;
        let page_len = page.len() as u32;
        rows.extend(page);
        offset = offset
            .checked_add(page_len)
            .ok_or_else(|| "relational query offset overflow".to_string())?;
        if page_len < page_limit {
            return Ok(rows);
        }
    }

    let overflow = query_rows_at_offset(database, table, columns, filters, 1, offset)?;
    if !overflow.is_empty() {
        return Err(format!(
            "relational query exceeds the supported row limit of {limit}"
        ));
    }
    Ok(rows)
}

pub(crate) fn query_rows_at_offset(
    database: &Storage,
    table: &str,
    columns: &[&str],
    filters: Vec<genesis_block_native::RelationalFilter>,
    limit: u32,
    offset: u32,
) -> Result<Vec<Value>, String> {
    let qualified_columns = columns
        .iter()
        .map(|column| format!("{table}.{column}"))
        .collect::<Vec<_>>();
    let qualified_filters = filters
        .into_iter()
        .map(|mut filter| {
            if !filter.column.contains('.') {
                filter.column = format!("{table}.{}", filter.column);
            }
            filter
        })
        .collect();
    database
        .query_relational(RelationalQuery {
            namespace: NAMESPACE.into(),
            table: table.into(),
            columns: qualified_columns.clone(),
            joins: vec![],
            filters: qualified_filters,
            limit: Some(limit),
            offset: Some(offset),
        })
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|row| {
            let values = row
                .as_object()
                .ok_or_else(|| "GenesisBlockDB returned a non-object relational row".to_string())?;
            let normalized = columns
                .iter()
                .zip(qualified_columns.iter())
                .filter_map(|(column, qualified)| {
                    values
                        .get(qualified)
                        .cloned()
                        .map(|value| ((*column).to_string(), value))
                })
                .collect::<serde_json::Map<_, _>>();
            Ok(Value::Object(normalized))
        })
        .collect()
}

fn mutation(
    table: &str,
    kind: RelationalMutationKind,
    values: Value,
    key: Option<Value>,
) -> RelationalRowMutation {
    RelationalRowMutation {
        table: table.into(),
        kind,
        values,
        key,
    }
}

fn apply(database: &Storage, operations: Vec<RelationalRowMutation>) -> Result<(), String> {
    for chunk in operations.chunks(1000) {
        if chunk.is_empty() {
            continue;
        }
        #[allow(unused_mut)]
        let mut batch_operations = chunk.to_vec();
        #[cfg(test)]
        if FAIL_NEXT_RELATIONAL_BATCH.with(|flag| flag.replace(false)) {
            batch_operations.push(mutation(
                "missing_test_table",
                RelationalMutationKind::Insert,
                json!({"id":"failure"}),
                None,
            ));
        }
        database
            .apply_relational_batch(RelationalMutationBatch {
                mutation_id: Uuid::new_v4().to_string(),
                namespace: NAMESPACE.into(),
                schema_version: SCHEMA_VERSION,
                operations: batch_operations,
            })
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    static FAIL_NEXT_RELATIONAL_BATCH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn stored_media_path(directory: &Path, track: &Track) -> Result<String, String> {
    if track.storage_kind != "managed" {
        return Ok(track.path.clone());
    }
    let relative = Path::new(&track.path)
        .strip_prefix(directory)
        .map_err(|_| "ตำแหน่ง offline อยู่นอกโฟลเดอร์ข้อมูลของ Lalin Play".to_string())?;
    if relative
        .components()
        .any(|part| matches!(part, Component::ParentDir | Component::Prefix(_)))
    {
        return Err("ตำแหน่งไฟล์ offline ไม่ถูกต้อง".into());
    }
    Ok(relative.to_string_lossy().replace('\\', "/"))
}

fn track_values(directory: &Path, track: &Track) -> Result<Value, String> {
    let play_count = i64::try_from(track.play_count).map_err(|_| "จำนวนครั้งที่ฟังเกินขอบเขตที่รองรับ")?;
    Ok(json!({
        "id": track.id,
        "media_path": stored_media_path(directory, track)?,
        "title": track.title,
        "artist": track.artist,
        "album": track.album,
        "duration": track.duration,
        "kind": if matches!(track.kind, crate::library::MediaKind::Video) { "video" } else { "audio" },
        "source_kind": track.source_kind,
        "storage_kind": track.storage_kind,
        "source_path": track.source_path,
        "content_hash": track.content_hash,
        "favorite": track.favorite,
        "play_count": play_count,
        "last_played_at": track.last_played_at,
        "publication_id": null,
        "publication_plan_digest": null,
        "publication_state": null,
        "publication_row_digest": null,
    }))
}

fn track_values_with_publication(
    directory: &Path,
    track: &Track,
    publication: &crate::local_media_store::PublicationFieldsV1,
) -> Result<Value, String> {
    let mut values = track_values(directory, track)?;
    let object = values
        .as_object_mut()
        .ok_or_else(|| "catalog row is not an object".to_string())?;
    object.insert("publication_id".into(), json!(publication.publication_id));
    object.insert(
        "publication_plan_digest".into(),
        json!(publication.plan_digest),
    );
    object.insert("publication_state".into(), json!(publication.state));
    object.insert(
        "publication_row_digest".into(),
        json!(publication.row_digest),
    );
    Ok(values)
}

fn track_values_preserving_publication(
    database: &Storage,
    directory: &Path,
    track: &Track,
) -> Result<Value, String> {
    let mut values = track_values(directory, track)?;
    let rows = query_rows(
        database,
        "tracks",
        TRACK_COLUMNS,
        vec![genesis_block_native::RelationalFilter::equal(
            "id",
            Value::String(track.id.clone()),
        )],
        1,
    )?;
    if let (Some(existing), Some(target)) = (rows.first(), values.as_object_mut()) {
        let keeps_published_content = track.storage_kind == "managed"
            && existing.get("storage_kind").and_then(Value::as_str) == Some("managed")
            && existing.get("content_hash").and_then(Value::as_str)
                == track.content_hash.as_deref()
            && existing
                .get("publication_id")
                .and_then(Value::as_str)
                .is_some();
        if keeps_published_content {
            for column in [
                "media_path",
                "title",
                "artist",
                "album",
                "duration",
                "kind",
                "source_kind",
                "storage_kind",
                "source_path",
                "content_hash",
                "publication_id",
                "publication_plan_digest",
                "publication_state",
                "publication_row_digest",
            ] {
                if let Some(value) = existing.get(column) {
                    target.insert(column.into(), value.clone());
                }
            }
        }
    }
    Ok(values)
}

fn publication_is_retired(database: &Storage, publication_id: &str) -> Result<bool, String> {
    Ok(!query_rows(
        database,
        "track_retirements",
        &["id"],
        vec![genesis_block_native::RelationalFilter::equal(
            "id",
            Value::String(publication_id.into()),
        )],
        1,
    )?
    .is_empty())
}

pub(crate) fn publication_is_retired_at(
    directory: &Path,
    publication_id: &str,
) -> Result<bool, String> {
    let database = open_database(directory)?;
    let database = database.lock().map_err(|error| error.to_string())?;
    publication_is_retired(&database, publication_id)
}

fn track_is_retired(database: &Storage, track_id: &str) -> Result<bool, String> {
    Ok(!query_rows(
        database,
        "track_retirements",
        &["id"],
        vec![genesis_block_native::RelationalFilter::equal(
            "track_id",
            Value::String(track_id.into()),
        )],
        1,
    )?
    .is_empty())
}

fn active_managed_publication_for_track(
    database: &Storage,
    track_id: &str,
) -> Result<Option<Value>, String> {
    let rows = query_rows(
        database,
        "tracks",
        &["id", "storage_kind", "content_hash", "publication_id"],
        vec![genesis_block_native::RelationalFilter::equal(
            "id",
            Value::String(track_id.into()),
        )],
        1,
    )?;
    let Some(row) = rows.into_iter().next() else {
        return Ok(None);
    };
    if row.get("storage_kind").and_then(Value::as_str) != Some("managed") {
        return Ok(None);
    }
    let Some(publication_id) = row.get("publication_id").and_then(Value::as_str) else {
        return Ok(None);
    };
    if publication_is_retired(database, publication_id)? {
        return Ok(None);
    }
    Ok(Some(row))
}

fn retirement_mutations_for_row(row: &Value) -> Vec<RelationalRowMutation> {
    if row.get("storage_kind").and_then(Value::as_str) != Some("managed") {
        return Vec::new();
    }
    let Some(track_id) = row.get("id").and_then(Value::as_str) else {
        return Vec::new();
    };
    let content_hash = row.get("content_hash").and_then(Value::as_str);
    let publication_id = row
        .get("publication_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| crate::local_media_store::publication_id_for_legacy_track(track_id));
    let mut retirement_ids = vec![publication_id];
    let track_retirement_id = crate::local_media_store::retirement_id_for_track(track_id);
    if !retirement_ids.contains(&track_retirement_id) {
        retirement_ids.push(track_retirement_id);
    }
    retirement_ids
        .into_iter()
        .map(|retirement_id| {
            mutation(
                "track_retirements",
                RelationalMutationKind::Upsert,
                json!({
                    "id": retirement_id,
                    "track_id": track_id,
                    "content_hash": content_hash,
                    "retired_at": now_millis(),
                }),
                None,
            )
        })
        .collect()
}

fn row_string(row: &Value, key: &str) -> Result<String, String> {
    row.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("GenesisBlockDB row missing text field {key}"))
}

fn row_optional_string(row: &Value, key: &str) -> Option<String> {
    row.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn track_from_row(directory: &Path, row: &Value) -> Result<Track, String> {
    let storage_kind = row_string(row, "storage_kind")?;
    let media_path = row_string(row, "media_path")?;
    let path = if storage_kind == "managed" {
        checked_managed_path(directory, &media_path)?
            .to_string_lossy()
            .to_string()
    } else {
        media_path
    };
    let kind = if row.get("kind").and_then(Value::as_str) == Some("video") {
        crate::library::MediaKind::Video
    } else {
        crate::library::MediaKind::Audio
    };
    Ok(Track {
        kind,
        id: row_string(row, "id")?,
        missing: !Path::new(&path).is_file(),
        path,
        title: row_string(row, "title")?,
        artist: row_optional_string(row, "artist"),
        album: row_optional_string(row, "album"),
        duration: row.get("duration").and_then(Value::as_f64),
        source_kind: row_string(row, "source_kind")?,
        storage_kind,
        source_path: row_optional_string(row, "source_path"),
        content_hash: row_optional_string(row, "content_hash"),
        favorite: row
            .get("favorite")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        play_count: row.get("play_count").and_then(Value::as_u64).unwrap_or(0),
        last_played_at: row.get("last_played_at").and_then(Value::as_i64),
    })
}

fn raw_track_rows(database: &Storage) -> Result<Vec<Value>, String> {
    query_rows(database, "tracks", TRACK_COLUMNS, vec![], MAX_TRACKS as u32)
}

fn managed_row_is_visible(
    database: &Storage,
    directory: &Path,
    row: &Value,
) -> Result<bool, String> {
    if row.get("storage_kind").and_then(Value::as_str) != Some("managed") {
        return Ok(true);
    }
    let Some(publication_id) = row.get("publication_id").and_then(Value::as_str) else {
        return Ok(false);
    };
    if publication_is_retired(database, publication_id)? {
        return Ok(false);
    }
    let Ok(Some(prepared)) = crate::local_media_store::load_publication(directory, publication_id)
    else {
        return Ok(false);
    };
    let Some(receipt) = prepared.commit_receipt.as_ref() else {
        return Ok(false);
    };
    if !crate::local_media_store::receipt_checksum_is_valid(receipt)
        || crate::local_media_store::verify_prepared_object(directory, &prepared).is_err()
    {
        return Ok(false);
    }
    let publication_rows = query_rows(
        database,
        "tracks",
        TRACK_COLUMNS,
        vec![genesis_block_native::RelationalFilter::equal(
            "publication_id",
            Value::String(publication_id.into()),
        )],
        MAX_TRACKS as u32,
    )?;
    let hash_rows = query_rows(
        database,
        "tracks",
        TRACK_COLUMNS,
        vec![genesis_block_native::RelationalFilter::equal(
            "content_hash",
            Value::String(prepared.plan.whole_sha256.clone()),
        )],
        MAX_TRACKS as u32,
    )?;
    if !crate::local_media_store::index_entries_match(&prepared, &publication_rows, &hash_rows) {
        return Ok(false);
    }
    for expected in &prepared.plan.expected_rows {
        let Some(planned_row) = publication_rows.iter().find(|candidate| {
            candidate.get("id").and_then(Value::as_str) == Some(expected.row_id.as_str())
        }) else {
            return Ok(false);
        };
        let row_digest = match crate::local_media_store::visible_row_digest(directory, planned_row)
        {
            Ok(digest) => digest,
            Err(_) => return Ok(false),
        };
        if crate::local_media_store::validate_row(directory, &prepared, planned_row).is_err()
            || row_digest != expected.row_digest
        {
            return Ok(false);
        }
    }
    Ok(publication_rows.len() == prepared.plan.expected_rows.len())
}

fn managed_recovery_candidate(
    database: &Storage,
    directory: &Path,
    row: &Value,
) -> Result<Option<ManagedRecoveryCandidate>, String> {
    if row.get("storage_kind").and_then(Value::as_str) != Some("managed") {
        return Ok(None);
    }
    let Some(publication_id) = row.get("publication_id").and_then(Value::as_str) else {
        return Ok(None);
    };
    // Removal retires the publication. A track-level record also covers a song that
    // was removed and then imported again, which must stay repairable.
    if publication_is_retired(database, publication_id)? {
        return Ok(None);
    }
    let prepared = match crate::local_media_store::load_publication(directory, publication_id) {
        Ok(Some(prepared)) => prepared,
        Ok(None) | Err(_) => return Ok(None),
    };
    let Some(receipt) = prepared.commit_receipt.as_ref() else {
        return Ok(None);
    };
    if !crate::local_media_store::receipt_checksum_is_valid(receipt)
        || row.get("content_hash").and_then(Value::as_str)
            != Some(prepared.plan.whole_sha256.as_str())
    {
        return Ok(None);
    }

    // Keep the same receipt, index, row-set and payload checks as the frozen
    // visibility predicate, while classifying the object's missing/corrupt bytes.
    let publication_rows = query_rows(
        database,
        "tracks",
        TRACK_COLUMNS,
        vec![genesis_block_native::RelationalFilter::equal(
            "publication_id",
            Value::String(publication_id.into()),
        )],
        MAX_TRACKS as u32,
    )?;
    let hash_rows = query_rows(
        database,
        "tracks",
        TRACK_COLUMNS,
        vec![genesis_block_native::RelationalFilter::equal(
            "content_hash",
            Value::String(prepared.plan.whole_sha256.clone()),
        )],
        MAX_TRACKS as u32,
    )?;
    if !crate::local_media_store::index_entries_match(&prepared, &publication_rows, &hash_rows) {
        return Ok(None);
    }
    for expected in &prepared.plan.expected_rows {
        let Some(planned_row) = publication_rows.iter().find(|candidate| {
            candidate.get("id").and_then(Value::as_str) == Some(expected.row_id.as_str())
        }) else {
            return Ok(None);
        };
        let Ok(row_digest) = crate::local_media_store::visible_row_digest(directory, planned_row)
        else {
            return Ok(None);
        };
        if crate::local_media_store::validate_row(directory, &prepared, planned_row).is_err()
            || row_digest != expected.row_digest
        {
            return Ok(None);
        }
    }
    if publication_rows.len() != prepared.plan.expected_rows.len() {
        return Ok(None);
    }

    let object_path = match checked_managed_path(directory, &prepared.object_receipt.relative_path)
    {
        Ok(path) => path,
        Err(_) => return Ok(None),
    };
    let reason = match fs::metadata(&object_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => "missing",
        Err(_) => return Ok(None),
        Ok(metadata) if !metadata.is_file() => return Ok(None),
        Ok(metadata) if metadata.len() != prepared.plan.byte_length => "corrupt",
        Ok(_) => match crate::media_validation::sha256_file(&object_path) {
            Ok(hash) if hash != prepared.plan.whole_sha256 => "corrupt",
            Ok(_) | Err(_) => return Ok(None),
        },
    };
    let Ok(track) = track_from_row(directory, row) else {
        return Ok(None);
    };
    let Some(ext) = object_path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_owned)
    else {
        return Ok(None);
    };
    let damaged = DamagedTrack {
        id: track.id.clone(),
        title: track.title.clone(),
        artist: track.artist.clone(),
        album: track.album.clone(),
        content_hash: prepared.plan.whole_sha256.clone(),
        ext,
        reason: reason.into(),
        source_path: track.source_path.clone(),
    };
    Ok(Some(ManagedRecoveryCandidate {
        track,
        damaged,
        prepared,
        object_path,
    }))
}

fn damaged_candidate_for_id(
    database: &Storage,
    directory: &Path,
    id: &str,
) -> Result<Option<ManagedRecoveryCandidate>, String> {
    let rows = query_rows(
        database,
        "tracks",
        TRACK_COLUMNS,
        vec![genesis_block_native::RelationalFilter::equal(
            "id",
            Value::String(id.into()),
        )],
        1,
    )?;
    rows.first()
        .map(|row| managed_recovery_candidate(database, directory, row))
        .transpose()
        .map(Option::flatten)
}

pub fn list_damaged_tracks(directory: &Path) -> Result<Vec<DamagedTrack>, String> {
    let database = open_database(directory)?;
    let database = database.lock().map_err(|error| error.to_string())?;
    let mut damaged = raw_track_rows(&database)?
        .iter()
        .filter_map(
            |row| match managed_recovery_candidate(&database, directory, row) {
                Ok(Some(candidate)) => Some(Ok(candidate.damaged)),
                Ok(None) => None,
                Err(error) => Some(Err(error)),
            },
        )
        .collect::<Result<Vec<_>, _>>()?;
    damaged.sort_by(|left, right| {
        left.title
            .to_lowercase()
            .cmp(&right.title.to_lowercase())
            .then(left.id.cmp(&right.id))
    });
    Ok(damaged)
}

pub fn damaged_track_for_id(directory: &Path, id: &str) -> Result<Option<DamagedTrack>, String> {
    let database = open_database(directory)?;
    let database = database.lock().map_err(|error| error.to_string())?;
    Ok(damaged_candidate_for_id(&database, directory, id)?.map(|candidate| candidate.damaged))
}

pub fn find_damaged_track_by_hash(directory: &Path, hash: &str) -> Result<Option<Track>, String> {
    let database = open_database(directory)?;
    let database = database.lock().map_err(|error| error.to_string())?;
    let rows = query_rows(
        &database,
        "tracks",
        TRACK_COLUMNS,
        vec![genesis_block_native::RelationalFilter::equal(
            "content_hash",
            Value::String(hash.into()),
        )],
        MAX_TRACKS as u32,
    )?;
    for row in &rows {
        if let Some(candidate) = managed_recovery_candidate(&database, directory, row)? {
            return Ok(Some(candidate.track));
        }
    }
    Ok(None)
}

fn write_recovery_object(
    source: &Path,
    destination: &Path,
    expected_hash: &str,
    expected_bytes: u64,
) -> Result<(), String> {
    let parent = destination
        .parent()
        .ok_or_else(|| "recovery:write-failed".to_string())?;
    fs::create_dir_all(parent).map_err(|_| "recovery:write-failed")?;
    let temporary = parent.join(format!(".restore-{}.tmp", Uuid::new_v4()));
    let result = (|| {
        let mut input = File::open(source).map_err(|_| "recovery:write-failed")?;
        let mut output = FsOpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|_| "recovery:write-failed")?;
        let copied = copy(&mut input, &mut output).map_err(|_| "recovery:write-failed")?;
        output.sync_all().map_err(|_| "recovery:write-failed")?;
        drop(output);
        if copied != expected_bytes
            || crate::media_validation::sha256_file(&temporary)
                .map_err(|_| "recovery:write-failed")?
                != expected_hash
        {
            return Err("recovery:content-mismatch".to_string());
        }
        if destination.exists() {
            return Err("recovery:write-failed".into());
        }
        fs::rename(&temporary, destination).map_err(|_| "recovery:write-failed")?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn rollback_recovery_object(
    destination: &Path,
    quarantine: Option<&Path>,
    object_installed: bool,
) -> Result<(), String> {
    if object_installed {
        fs::remove_file(destination).map_err(|error| error.to_string())?;
    }
    if let Some(quarantine) = quarantine {
        fs::rename(quarantine, destination).map_err(|error| error.to_string())?;
    }
    Ok(())
}

pub fn restore_managed_track<AllowFile>(
    directory: &Path,
    id: &str,
    source_path: &str,
    allow_file: AllowFile,
) -> Result<Track, String>
where
    AllowFile: FnOnce(&Path) -> Result<(), String>,
{
    let database = open_database(directory).map_err(|_| "recovery:write-failed")?;
    let database = database.lock().map_err(|_| "recovery:write-failed")?;
    let candidate = damaged_candidate_for_id(&database, directory, id)
        .map_err(|_| "recovery:not-recoverable")?
        .ok_or("recovery:not-recoverable")?;
    let source =
        crate::media_validation::validate_media_file(source_path).map_err(|error| match error {
            crate::media_validation::MediaFileValidationError::InvalidPath
            | crate::media_validation::MediaFileValidationError::NotFound
            | crate::media_validation::MediaFileValidationError::NotAFile => {
                "recovery:invalid-path"
            }
            crate::media_validation::MediaFileValidationError::ForbiddenNamespace
            | crate::media_validation::MediaFileValidationError::NotLocal => "recovery:not-local",
            crate::media_validation::MediaFileValidationError::UnsupportedType => {
                "recovery:unsupported-type"
            }
        })?;
    let source_hash =
        crate::media_validation::sha256_file(&source).map_err(|_| "recovery:invalid-path")?;
    if source_hash != candidate.damaged.content_hash {
        return Err("recovery:content-mismatch".into());
    }

    let mut quarantined = None;
    let mut quarantine_dir_created = false;
    if candidate.damaged.reason == "corrupt" {
        let quarantine_dir = directory.join("media").join("quarantine");
        let quarantine_dir_existed = quarantine_dir.is_dir();
        fs::create_dir_all(&quarantine_dir).map_err(|_| "recovery:write-failed")?;
        quarantine_dir_created = !quarantine_dir_existed;
        let quarantine = quarantine_dir.join(format!(
            "{}.{}.{}",
            candidate.damaged.content_hash,
            candidate.damaged.ext,
            now_millis()
        ));
        if quarantine.exists() {
            if !quarantine_dir_existed {
                let _ = fs::remove_dir(&quarantine_dir);
            }
            return Err("recovery:write-failed".into());
        }
        if fs::rename(&candidate.object_path, &quarantine).is_err() {
            if !quarantine_dir_existed {
                let _ = fs::remove_dir(&quarantine_dir);
            }
            return Err("recovery:write-failed".into());
        }
        quarantined = Some(quarantine);
    }

    let mut object_installed = false;
    let restore_result = (|| {
        write_recovery_object(
            &source,
            &candidate.object_path,
            &candidate.damaged.content_hash,
            candidate.prepared.plan.byte_length,
        )?;
        object_installed = true;
        let rows = query_rows(
            &database,
            "tracks",
            TRACK_COLUMNS,
            vec![genesis_block_native::RelationalFilter::equal(
                "id",
                Value::String(id.into()),
            )],
            1,
        )
        .map_err(|_| "recovery:verify-failed")?;
        let row = rows.first().ok_or("recovery:verify-failed")?;
        if !managed_row_is_visible(&database, directory, row)
            .map_err(|_| "recovery:verify-failed")?
        {
            return Err("recovery:verify-failed".into());
        }
        let track =
            track_from_row(directory, row).map_err(|_| "recovery:verify-failed".to_string())?;
        allow_file(&candidate.object_path).map_err(|_| "recovery:write-failed")?;
        Ok(track)
    })();

    match restore_result {
        Ok(track) => Ok(track),
        Err(error) => {
            let rollback = rollback_recovery_object(
                &candidate.object_path,
                quarantined.as_deref(),
                object_installed,
            );
            if let Err(rollback_error) = rollback {
                return Err(format!(
                    "recovery:write-failed: rollback failed: {rollback_error}"
                ));
            }
            if quarantine_dir_created {
                if let Some(quarantine) = quarantined.as_deref() {
                    if let Some(quarantine_dir) = quarantine.parent() {
                        let _ = fs::remove_dir(quarantine_dir);
                    }
                }
            }
            Err(error)
        }
    }
}

fn read_catalog_from(database: &Storage, directory: &Path) -> Result<Library, String> {
    let rows = raw_track_rows(database)?;
    let mut tracks = rows
        .iter()
        .filter_map(
            |row| match managed_row_is_visible(database, directory, row) {
                Ok(true) => Some(Ok(row)),
                Ok(false) => None,
                Err(error) => Some(Err(error)),
            },
        )
        .map(|row| track_from_row(directory, row?))
        .collect::<Result<Vec<_>, _>>()?;
    tracks.sort_by(|left, right| {
        left.title
            .to_lowercase()
            .cmp(&right.title.to_lowercase())
            .then(left.id.cmp(&right.id))
    });
    Ok(Library { version: 1, tracks })
}

fn setting(database: &Storage, key: &str) -> Result<Option<String>, String> {
    let rows = query_rows(
        database,
        "settings",
        &["id", "value"],
        vec![genesis_block_native::RelationalFilter::equal(
            "id",
            Value::String(key.into()),
        )],
        1,
    )?;
    Ok(rows
        .first()
        .and_then(|row| row.get("value").and_then(Value::as_str))
        .map(str::to_owned))
}

fn set_setting(database: &Storage, key: &str, value: &str) -> Result<(), String> {
    apply(
        database,
        vec![mutation(
            "settings",
            RelationalMutationKind::Upsert,
            json!({ "id": key, "value": value }),
            None,
        )],
    )
}

pub fn initialize_catalog(directory: &Path) -> Result<Library, String> {
    let database = open_database(directory)?;
    let database = database.lock().map_err(|error| error.to_string())?;
    let imported = setting(&database, "legacy_catalog_imported")?.as_deref() == Some("true");
    if !imported {
        let legacy_path = directory.join(LEGACY_FILE);
        if legacy_path.exists() {
            if fs::metadata(&legacy_path)
                .map_err(|error| error.to_string())?
                .len()
                > 16 * 1024 * 1024
            {
                return Err("คลังเดิมมีขนาดเกินขอบเขตที่รองรับ; เก็บไฟล์เดิมไว้โดยไม่เขียนทับ".into());
            }
            let legacy: Library =
                serde_json::from_slice(&fs::read(&legacy_path).map_err(|error| error.to_string())?)
                    .map_err(|error| format!("อ่านคลังเดิมไม่ได้; ไม่เขียนทับข้อมูล: {error}"))?;
            if legacy.version != 1 || legacy.tracks.len() > MAX_TRACKS {
                return Err("รุ่นหรือจำนวนรายการในคลังเดิมไม่รองรับ; เก็บไฟล์เดิมไว้โดยไม่เขียนทับ".into());
            }
            if !legacy.tracks.is_empty() {
                replace_catalog_in_storage(&database, directory, &legacy)?;
            }
        }
        set_setting(&database, "legacy_catalog_imported", "true")?;
    }
    if setting(&database, "cache_enabled")?.is_none() {
        set_setting(&database, "cache_enabled", "true")?;
    }
    if setting(&database, "cache_quota_bytes")?.is_none() {
        set_setting(
            &database,
            "cache_quota_bytes",
            &DEFAULT_CACHE_QUOTA.to_string(),
        )?;
    }
    reconcile_at_startup(&database, directory)?;
    migrate_unpublished_managed_rows(&database, directory)?;
    reconcile_at_startup(&database, directory)?;
    read_catalog_from(&database, directory)
}

pub fn replace_catalog(directory: &Path, library: &Library) -> Result<(), String> {
    if library.tracks.len() > MAX_TRACKS {
        return Err("คลังรองรับไม่เกิน 10,000 ไฟล์ในรุ่นนี้".into());
    }
    let database = open_database(directory)?;
    let database = database.lock().map_err(|error| error.to_string())?;
    replace_catalog_in_storage(&database, directory, library)?;
    set_setting(&database, "legacy_catalog_imported", "true")
}

fn replace_catalog_in_storage(
    database: &Storage,
    directory: &Path,
    library: &Library,
) -> Result<(), String> {
    let existing = raw_track_rows(database)?;
    let mut replacement_tracks = Vec::new();
    let mut protected_active_ids = HashSet::new();
    for track in &library.tracks {
        if track_is_retired(database, &track.id)? {
            match active_managed_publication_for_track(database, &track.id)? {
                Some(active)
                    if track.storage_kind == "managed"
                        && track.content_hash.as_deref()
                            == active.get("content_hash").and_then(Value::as_str) =>
                {
                    replacement_tracks.push(track);
                }
                Some(_) => {
                    protected_active_ids.insert(track.id.as_str());
                }
                None => {}
            }
        } else {
            replacement_tracks.push(track);
        }
    }
    // A row the catalog cannot show was never offered to the caller, so leaving it
    // out of the replacement is not a removal. Keep it for repair.
    let listed = library
        .tracks
        .iter()
        .map(|track| track.id.as_str())
        .collect::<HashSet<_>>();
    for row in &existing {
        let Some(id) = row.get("id").and_then(Value::as_str) else {
            continue;
        };
        if row.get("storage_kind").and_then(Value::as_str) != Some("managed") || listed.contains(id)
        {
            continue;
        }
        // The track-level record outlives a later re-import, so ask the publication.
        let retired = match row.get("publication_id").and_then(Value::as_str) {
            Some(publication_id) => publication_is_retired(database, publication_id)?,
            None => track_is_retired(database, id)?,
        };
        if !retired && !managed_row_is_visible(database, directory, row)? {
            protected_active_ids.insert(id);
        }
    }
    let desired_by_id = replacement_tracks
        .iter()
        .map(|track| (track.id.as_str(), *track))
        .collect::<HashMap<_, _>>();
    let desired = replacement_tracks
        .iter()
        .map(|track| track.id.as_str())
        .chain(protected_active_ids.iter().copied())
        .collect::<HashSet<_>>();
    // Kept rows count too: a table over the limit cannot be read again at all.
    if desired.len() > MAX_TRACKS {
        return Err("คลังรองรับไม่เกิน 10,000 ไฟล์ในรุ่นนี้".into());
    }
    let retirements = existing
        .iter()
        .filter(|row| row.get("storage_kind").and_then(Value::as_str) == Some("managed"))
        .filter(|row| {
            let Some(id) = row.get("id").and_then(Value::as_str) else {
                return false;
            };
            if protected_active_ids.contains(id) {
                return false;
            }
            desired_by_id.get(id).map_or(true, |track| {
                track.storage_kind != "managed"
                    || track.content_hash.as_deref()
                        != row.get("content_hash").and_then(Value::as_str)
            })
        })
        .flat_map(retirement_mutations_for_row)
        .collect::<Vec<_>>();
    if !retirements.is_empty() {
        apply(database, retirements)?;
    }
    let mut deletes = existing
        .iter()
        .filter_map(|row| row.get("id").and_then(Value::as_str))
        .filter(|id| !desired.contains(id) && !protected_active_ids.contains(id))
        .map(|id| {
            mutation(
                "tracks",
                RelationalMutationKind::Delete,
                Value::Null,
                Some(json!({ "id": id })),
            )
        })
        .collect::<Vec<_>>();
    let mut upserts = replacement_tracks
        .iter()
        .map(|track| {
            Ok(mutation(
                "tracks",
                RelationalMutationKind::Upsert,
                track_values_preserving_publication(database, directory, track)?,
                None,
            ))
        })
        .collect::<Result<Vec<_>, String>>()?;
    upserts.append(&mut deletes);
    apply(database, upserts)
}

pub fn read_catalog(directory: &Path) -> Result<Library, String> {
    let database = open_database(directory)?;
    let database = database.lock().map_err(|error| error.to_string())?;
    read_catalog_from(&database, directory)
}

pub fn track_for_relink(directory: &Path, id: &str) -> Result<Track, String> {
    let database = open_database(directory).map_err(|_| "relink:write-failed")?;
    let database = database.lock().map_err(|_| "relink:write-failed")?;
    let rows = query_rows(
        &database,
        "tracks",
        TRACK_COLUMNS,
        vec![genesis_block_native::RelationalFilter::equal(
            "id",
            Value::String(id.into()),
        )],
        1,
    )
    .map_err(|_| "relink:write-failed")?;
    if track_is_retired(&database, id).map_err(|_| "relink:write-failed")? {
        return Err("relink:retired-track".into());
    }
    let row = rows.first().ok_or("relink:unknown-track")?;
    if row.get("storage_kind").and_then(Value::as_str) == Some("managed") {
        return Err("relink:managed-unsupported".into());
    }
    track_from_row(directory, row).map_err(|_| "relink:write-failed".into())
}

pub fn relink_track<HashFile, AllowFile>(
    directory: &Path,
    id: &str,
    path: &str,
    accept_different_content: bool,
    hash_file: HashFile,
    allow_file: AllowFile,
) -> Result<Track, String>
where
    HashFile: FnOnce(&Path) -> Result<String, String>,
    AllowFile: FnOnce(&Path) -> Result<(), String>,
{
    let database = open_database(directory).map_err(|_| "relink:write-failed")?;
    let database = database.lock().map_err(|_| "relink:write-failed")?;
    let rows = query_rows(
        &database,
        "tracks",
        TRACK_COLUMNS,
        vec![genesis_block_native::RelationalFilter::equal(
            "id",
            Value::String(id.into()),
        )],
        1,
    )
    .map_err(|_| "relink:write-failed")?;
    if track_is_retired(&database, id).map_err(|_| "relink:write-failed")? {
        return Err("relink:retired-track".into());
    }
    let row = rows.first().ok_or("relink:unknown-track")?;
    if row.get("storage_kind").and_then(Value::as_str) == Some("managed") {
        return Err("relink:managed-unsupported".into());
    }
    if path.starts_with("\\\\") || path.starts_with("//") {
        return Err("relink:not-local".into());
    }

    let canonical =
        crate::media_validation::validate_media_file(path).map_err(|error| error.relink_code())?;
    let content_hash = hash_file(&canonical).map_err(|_| "relink:not-a-file")?;
    let canonical_text = canonical.to_string_lossy().into_owned();

    for candidate in raw_track_rows(&database).map_err(|_| "relink:write-failed")? {
        let candidate_id = row_string(&candidate, "id").map_err(|_| "relink:write-failed")?;
        if candidate_id == id
            || (candidate.get("media_path").and_then(Value::as_str)
                != Some(canonical_text.as_str())
                && candidate.get("source_path").and_then(Value::as_str)
                    != Some(canonical_text.as_str()))
        {
            continue;
        }
        if track_is_retired(&database, &candidate_id).map_err(|_| "relink:write-failed")? {
            continue;
        }
        let title = candidate
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default();
        return Err(format!("relink:duplicate:{title}"));
    }

    if row
        .get("content_hash")
        .and_then(Value::as_str)
        .is_some_and(|existing_hash| existing_hash != content_hash.as_str())
        && !accept_different_content
    {
        return Err("relink:different-content".into());
    }
    let mut track = track_from_row(directory, row).map_err(|_| "relink:write-failed")?;
    let discovered = crate::library::track(&canonical);
    if track.title.trim().is_empty() {
        track.title = discovered.title;
    }
    if track
        .artist
        .as_deref()
        .is_none_or(|value| value.trim().is_empty())
    {
        track.artist = discovered.artist;
    }
    if track
        .album
        .as_deref()
        .is_none_or(|value| value.trim().is_empty())
    {
        track.album = discovered.album;
    }
    if track.duration.is_none() {
        track.duration = discovered.duration;
    }
    track.path = canonical_text.clone();
    track.kind = crate::library::media_kind(&canonical);
    track.source_path = Some(canonical_text);
    track.content_hash = Some(content_hash);
    track.missing = false;

    allow_file(&canonical).map_err(|_| "relink:write-failed")?;
    let values = track_values_preserving_publication(&database, directory, &track)
        .map_err(|_| "relink:write-failed")?;
    apply(
        &database,
        vec![mutation(
            "tracks",
            RelationalMutationKind::Upsert,
            values,
            None,
        )],
    )
    .map_err(|_| "relink:write-failed")?;
    Ok(track)
}

pub fn publish_prepared(
    directory: &Path,
    prepared: &crate::local_media_store::PreparedPublicationV1,
) -> Result<Track, String> {
    let database = open_database(directory)?;
    let database = database.lock().map_err(|error| error.to_string())?;
    publish_prepared_locked(&database, directory, prepared)
}

/// Startup reconciliation. A conflicting publication stays hidden by the visibility
/// predicate, so it is not a reason to keep the whole library closed.
fn reconcile_at_startup(database: &Storage, directory: &Path) -> Result<(), String> {
    match reconcile_publications_locked(database, directory) {
        Err(error) if !error.starts_with("RECONCILIATION_REQUIRED") => Err(error),
        _ => Ok(()),
    }
}

fn reconcile_publications_locked(database: &Storage, directory: &Path) -> Result<(), String> {
    let mut conflict = Ok(());
    for publication_id in crate::local_media_store::publication_ids(directory)? {
        if publication_is_retired(database, &publication_id)? {
            continue;
        }
        // One unreadable journal or damaged object must not stop startup.
        let Ok(Some(prepared)) =
            crate::local_media_store::load_publication(directory, &publication_id)
        else {
            continue;
        };
        if let Err(error) = publish_prepared_locked(database, directory, &prepared) {
            // Publishing verifies the object before it writes anything, so skipping a
            // damaged one leaves its row and journal for repair. Other errors still stop.
            if crate::local_media_store::verify_prepared_object(directory, &prepared).is_ok() {
                if !error.starts_with("RECONCILIATION_REQUIRED") {
                    return Err(error);
                }
                // Report the conflict only after the remaining publications are done.
                conflict = Err(error);
            }
        }
    }
    conflict
}

fn migrate_unpublished_managed_rows(database: &Storage, directory: &Path) -> Result<(), String> {
    for row in raw_track_rows(database)? {
        if row.get("storage_kind").and_then(Value::as_str) != Some("managed")
            || row.get("publication_id").and_then(Value::as_str).is_some()
        {
            continue;
        }
        let track_id = row_string(&row, "id")?;
        if track_is_retired(database, &track_id)? {
            continue;
        }
        let mut track = track_from_row(directory, &row)?;
        let source = PathBuf::from(&track.path);
        if !source.is_file() {
            continue;
        }
        let publication_id = crate::local_media_store::publication_id_for_legacy_track(&track.id);
        let staged =
            crate::local_media_store::stage_local_file(directory, &publication_id, &source)?;
        let object_receipt = crate::local_media_store::finalize_object(directory, &staged)?;
        track.path = directory
            .join(&object_receipt.relative_path)
            .to_string_lossy()
            .to_string();
        track.content_hash = Some(object_receipt.whole_sha256.clone());
        track.missing = false;
        let prepared =
            crate::local_media_store::prepare_publication(directory, object_receipt, track)?;
        publish_prepared_locked(database, directory, &prepared)?;
    }
    Ok(())
}

fn publish_prepared_locked(
    database: &Storage,
    directory: &Path,
    prepared: &crate::local_media_store::PreparedPublicationV1,
) -> Result<Track, String> {
    if publication_is_retired(database, &prepared.plan.publication_id)? {
        return Err("PUBLICATION_RETIRED".into());
    }
    crate::local_media_store::verify_prepared_object(directory, prepared)?;
    let journal_state =
        crate::local_media_store::load_publication(directory, &prepared.plan.publication_id)?
            .ok_or_else(|| "PUBLICATION_JOURNAL_MISSING".to_string())?;
    if journal_state.plan != prepared.plan
        || journal_state.object_receipt != prepared.object_receipt
        || journal_state.publication != prepared.publication
    {
        return Err(
            "RECONCILIATION_REQUIRED: publication plan differs from durable journal".into(),
        );
    }

    let publication_rows = query_rows(
        database,
        "tracks",
        TRACK_COLUMNS,
        vec![genesis_block_native::RelationalFilter::equal(
            "publication_id",
            Value::String(prepared.plan.publication_id.clone()),
        )],
        MAX_TRACKS as u32,
    )?;
    if publication_rows.len() > prepared.plan.expected_rows.len() {
        return Err("RECONCILIATION_REQUIRED: unexpected Genesis rows for publication".into());
    }
    for row in &publication_rows {
        if crate::local_media_store::validate_row(directory, prepared, row).is_err() {
            return Err("RECONCILIATION_REQUIRED: conflicting Genesis publication row".into());
        }
    }

    let expected = &prepared.plan.expected_rows[0];
    let current_by_id = query_rows(
        database,
        "tracks",
        TRACK_COLUMNS,
        vec![genesis_block_native::RelationalFilter::equal(
            "id",
            Value::String(expected.row_id.clone()),
        )],
        1,
    )?;
    if let Some(current) = current_by_id.first() {
        let current_publication = current.get("publication_id").and_then(Value::as_str);
        if current_publication == Some(prepared.plan.publication_id.as_str()) {
            crate::local_media_store::validate_row(directory, prepared, current)
                .map_err(|_| "RECONCILIATION_REQUIRED: conflicting Genesis publication row")?;
        } else if current_publication.is_some() {
            return Err(
                "RECONCILIATION_REQUIRED: catalog row belongs to another publication".into(),
            );
        } else {
            apply(
                database,
                vec![mutation(
                    "tracks",
                    RelationalMutationKind::Upsert,
                    track_values_with_publication(
                        directory,
                        &prepared.track,
                        &prepared.publication,
                    )?,
                    None,
                )],
            )?;
        }
    } else {
        apply(
            database,
            vec![mutation(
                "tracks",
                RelationalMutationKind::Upsert,
                track_values_with_publication(directory, &prepared.track, &prepared.publication)?,
                None,
            )],
        )?;
    }

    let rows_by_publication = query_rows(
        database,
        "tracks",
        TRACK_COLUMNS,
        vec![genesis_block_native::RelationalFilter::equal(
            "publication_id",
            Value::String(prepared.plan.publication_id.clone()),
        )],
        MAX_TRACKS as u32,
    )?;
    let rows_by_hash = query_rows(
        database,
        "tracks",
        TRACK_COLUMNS,
        vec![genesis_block_native::RelationalFilter::equal(
            "content_hash",
            Value::String(prepared.plan.whole_sha256.clone()),
        )],
        MAX_TRACKS as u32,
    )?;
    if rows_by_publication.len() != prepared.plan.expected_rows.len()
        || !crate::local_media_store::index_entries_match(
            prepared,
            &rows_by_publication,
            &rows_by_hash,
        )
    {
        return Err("RECONCILIATION_REQUIRED: Genesis publication readback is incomplete".into());
    }
    for planned in &prepared.plan.expected_rows {
        let row = rows_by_publication
            .iter()
            .find(|row| row.get("id").and_then(Value::as_str) == Some(planned.row_id.as_str()))
            .ok_or_else(|| "RECONCILIATION_REQUIRED: planned Genesis row is missing".to_string())?;
        crate::local_media_store::validate_row(directory, prepared, row)
            .map_err(|_| "RECONCILIATION_REQUIRED: Genesis row readback mismatch")?;
        let row_digest = crate::local_media_store::visible_row_digest(directory, row)
            .map_err(|_| "RECONCILIATION_REQUIRED: Genesis row digest unreadable")?;
        if row_digest != planned.row_digest {
            return Err("RECONCILIATION_REQUIRED: Genesis row digest mismatch".into());
        }
    }

    #[cfg(test)]
    trip_publication_failpoint(PublicationFailpoint::AfterGenesisReadbackBeforeReceipt)?;

    if journal_state.commit_receipt.is_none() {
        crate::local_media_store::commit_receipt(directory, prepared)?;
    } else if !crate::local_media_store::receipt_checksum_is_valid(
        journal_state
            .commit_receipt
            .as_ref()
            .expect("checked above"),
    ) {
        return Err("RECONCILIATION_REQUIRED: durable receipt checksum invalid".into());
    }

    let readback = query_rows(
        database,
        "tracks",
        TRACK_COLUMNS,
        vec![genesis_block_native::RelationalFilter::equal(
            "publication_id",
            Value::String(prepared.plan.publication_id.clone()),
        )],
        MAX_TRACKS as u32,
    )?;
    if readback.len() != prepared.plan.expected_rows.len()
        || !readback
            .iter()
            .all(|row| managed_row_is_visible(database, directory, row).unwrap_or(false))
    {
        return Err("RECONCILIATION_REQUIRED: committed catalog visibility readback failed".into());
    }
    crate::local_media_store::discard_stage_after_commit(directory, &prepared.plan.publication_id)?;
    track_from_row(directory, &readback[0])
}

fn checked_managed_path(directory: &Path, relative: &str) -> Result<PathBuf, String> {
    let path = Path::new(relative);
    if path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::Prefix(_)))
        || !path.starts_with("media")
    {
        return Err("ตำแหน่งไฟล์ในคลัง offline ไม่ถูกต้อง".into());
    }
    let media_root = directory.join("media");
    let absolute = directory.join(path);
    if !absolute.starts_with(media_root) {
        return Err("ตำแหน่งไฟล์ในคลัง offline อยู่นอกขอบเขต".into());
    }
    Ok(absolute)
}

pub fn add_track(directory: &Path, track: &Track) -> Result<(), String> {
    if track.storage_kind == "managed" {
        return Err("managed media requires a verified publication receipt".into());
    }
    let database = open_database(directory)?;
    let database = database.lock().map_err(|error| error.to_string())?;
    apply(
        &database,
        vec![mutation(
            "tracks",
            RelationalMutationKind::Upsert,
            track_values(directory, track)?,
            None,
        )],
    )
}

pub fn remove_track(directory: &Path, id: &str) -> Result<(), String> {
    let database = open_database(directory)?;
    let database = database.lock().map_err(|error| error.to_string())?;
    let rows = query_rows(
        &database,
        "tracks",
        TRACK_COLUMNS,
        vec![genesis_block_native::RelationalFilter::equal(
            "id",
            Value::String(id.into()),
        )],
        1,
    )?;
    let mut operations = rows
        .first()
        .map(retirement_mutations_for_row)
        .unwrap_or_default();
    operations.push(mutation(
        "tracks",
        RelationalMutationKind::Delete,
        Value::Null,
        Some(json!({ "id": id })),
    ));
    apply(&database, operations)
}

pub fn set_favorite(directory: &Path, id: &str, favorite: bool) -> Result<(), String> {
    let database = open_database(directory)?;
    let database = database.lock().map_err(|error| error.to_string())?;
    let mut track = read_catalog_from(&database, directory)?
        .tracks
        .into_iter()
        .find(|track| track.id == id)
        .ok_or("ไม่พบเพลงนี้ในคลัง")?;
    track.favorite = favorite;
    apply(
        &database,
        vec![mutation(
            "tracks",
            RelationalMutationKind::Upsert,
            track_values_preserving_publication(&database, directory, &track)?,
            None,
        )],
    )
}

pub fn record_listen(directory: &Path, id: &str) -> Result<i64, String> {
    let database = open_database(directory)?;
    let database = database.lock().map_err(|error| error.to_string())?;
    let mut track = read_catalog_from(&database, directory)?
        .tracks
        .into_iter()
        .find(|track| track.id == id)
        .ok_or("ไม่พบเพลงนี้ในคลัง")?;
    let played_at = now_millis();
    track.play_count = track.play_count.saturating_add(1);
    track.last_played_at = Some(played_at);
    apply(
        &database,
        vec![
            mutation(
                "tracks",
                RelationalMutationKind::Upsert,
                track_values_preserving_publication(&database, directory, &track)?,
                None,
            ),
            mutation(
                "play_history",
                RelationalMutationKind::Insert,
                json!({ "id": Uuid::new_v4().to_string(), "track_id": id, "played_at": played_at }),
                None,
            ),
        ],
    )?;
    Ok(played_at)
}

fn find_track(directory: &Path, column: &str, value: &str) -> Result<Option<Track>, String> {
    let database = open_database(directory)?;
    let database = database.lock().map_err(|error| error.to_string())?;
    let library = read_catalog_from(&database, directory)?;
    Ok(library.tracks.into_iter().find(|track| match column {
        "content_hash" => track.content_hash.as_deref() == Some(value),
        "source_path" => track.source_path.as_deref() == Some(value),
        "media_path" => track.path == value,
        _ => false,
    }))
}

pub fn find_track_by_hash(directory: &Path, hash: &str) -> Result<Option<Track>, String> {
    find_track(directory, "content_hash", hash)
}

pub fn find_track_by_source(directory: &Path, source_path: &str) -> Result<Option<Track>, String> {
    find_track(directory, "source_path", source_path)?.map_or_else(
        || find_track(directory, "media_path", source_path),
        |track| Ok(Some(track)),
    )
}

fn rows_as_youtube(rows: &[Value]) -> Result<Vec<YoutubeLink>, String> {
    rows.iter()
        .map(|row| {
            Ok(YoutubeLink {
                id: row_string(row, "id")?,
                url: row_string(row, "url")?,
                title: row_string(row, "title")?,
                added_at: row
                    .get("added_at")
                    .and_then(Value::as_i64)
                    .unwrap_or_default(),
            })
        })
        .collect()
}

pub fn youtube_links(directory: &Path) -> Result<Vec<YoutubeLink>, String> {
    let database = open_database(directory)?;
    let database = database.lock().map_err(|error| error.to_string())?;
    let rows = query_rows(
        &database,
        "youtube_links",
        &["id", "url", "title", "added_at"],
        vec![],
        MAX_TRACKS as u32,
    )?;
    let mut items = rows_as_youtube(&rows)?;
    items.sort_by(|left, right| right.added_at.cmp(&left.added_at));
    Ok(items)
}

pub fn add_youtube_link(directory: &Path, url: &str, title: &str) -> Result<YoutubeLink, String> {
    let url = url.trim();
    let title = title.trim();
    if url.len() > 2_048 || title.len() > 240 || title.is_empty() {
        return Err("ลิงก์หรือชื่อรายการยาวเกินขอบเขตที่รองรับ".into());
    }
    if !is_official_youtube_url(url) {
        return Err("รับเฉพาะ HTTPS URL จาก youtube.com หรือ youtu.be อย่างเป็นทางการ".into());
    }
    let link = YoutubeLink {
        id: format!("youtube:{}", crate::library::sha256_bytes(url.as_bytes())),
        url: url.into(),
        title: title.into(),
        added_at: now_millis(),
    };
    let database = open_database(directory)?;
    let database = database.lock().map_err(|error| error.to_string())?;
    apply(
        &database,
        vec![mutation(
            "youtube_links",
            RelationalMutationKind::Upsert,
            json!({ "id": link.id, "url": link.url, "title": link.title, "added_at": link.added_at }),
            None,
        )],
    )?;
    Ok(link)
}

fn is_official_youtube_url(url: &str) -> bool {
    if url.chars().any(char::is_whitespace) {
        return false;
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.to_ascii_lowercase();
    if !matches!(
        host.as_str(),
        "youtube.com"
            | "www.youtube.com"
            | "m.youtube.com"
            | "music.youtube.com"
            | "youtu.be"
            | "www.youtu.be"
    ) {
        return false;
    }
    let suffix = &rest[authority.len()..];
    !suffix.to_ascii_lowercase().starts_with("/redirect")
}

pub fn youtube_link_url(directory: &Path, id: &str) -> Result<String, String> {
    let database = open_database(directory)?;
    let database = database.lock().map_err(|error| error.to_string())?;
    let rows = query_rows(
        &database,
        "youtube_links",
        &["id", "url"],
        vec![genesis_block_native::RelationalFilter::equal(
            "id",
            Value::String(id.into()),
        )],
        1,
    )?;
    rows.first()
        .and_then(|row| row.get("url").and_then(Value::as_str))
        .map(str::to_owned)
        .ok_or_else(|| "ไม่พบ YouTube link นี้ในคลัง".into())
}

pub fn remove_youtube_link(directory: &Path, id: &str) -> Result<(), String> {
    let database = open_database(directory)?;
    let database = database.lock().map_err(|error| error.to_string())?;
    apply(
        &database,
        vec![mutation(
            "youtube_links",
            RelationalMutationKind::Delete,
            Value::Null,
            Some(json!({ "id": id })),
        )],
    )
}

pub fn cache_settings(directory: &Path) -> Result<CacheSettings, String> {
    let database = open_database(directory)?;
    let database = database.lock().map_err(|error| error.to_string())?;
    let enabled = setting(&database, "cache_enabled")?.as_deref() == Some("true");
    let quota_bytes = setting(&database, "cache_quota_bytes")?
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(DEFAULT_CACHE_QUOTA)
        .min(MAX_CACHE_QUOTA);
    let cache_rows = query_rows(&database, "cache_entries", &["size_bytes"], vec![], 10_000)?;
    let used_bytes = cache_rows
        .iter()
        .filter_map(|row| row.get("size_bytes").and_then(Value::as_u64))
        .sum();
    let authorized_sources = read_catalog_from(&database, directory)?
        .tracks
        .iter()
        .filter(|track| track.source_kind == "authorized")
        .count() as u32;
    Ok(CacheSettings {
        enabled,
        quota_bytes,
        used_bytes,
        authorized_sources,
    })
}

pub fn update_cache_settings(
    directory: &Path,
    enabled: bool,
    quota_bytes: u64,
) -> Result<CacheSettings, String> {
    if !(64 * 1024 * 1024..=MAX_CACHE_QUOTA).contains(&quota_bytes) {
        return Err("Cache quota ต้องอยู่ระหว่าง 64 MiB ถึง 100 GiB".into());
    }
    let database = open_database(directory)?;
    let database = database.lock().map_err(|error| error.to_string())?;
    set_setting(
        &database,
        "cache_enabled",
        if enabled { "true" } else { "false" },
    )?;
    set_setting(&database, "cache_quota_bytes", &quota_bytes.to_string())?;
    evict_to_quota(&database, directory, quota_bytes)?;
    drop(database);
    cache_settings(directory)
}

fn evict_to_quota(database: &Storage, directory: &Path, quota_bytes: u64) -> Result<(), String> {
    let rows = query_rows(
        database,
        "cache_entries",
        &[
            "id",
            "relative_path",
            "size_bytes",
            "pinned",
            "source_kind",
            "last_accessed_at",
        ],
        vec![],
        10_000,
    )?;
    let mut entries = rows
        .into_iter()
        .filter(|row| {
            row.get("pinned").and_then(Value::as_bool) != Some(true)
                && row.get("source_kind").and_then(Value::as_str) == Some("authorized")
        })
        .collect::<Vec<_>>();
    entries.sort_by_key(|row| {
        row.get("last_accessed_at")
            .and_then(Value::as_i64)
            .unwrap_or_default()
    });
    let mut used = entries
        .iter()
        .filter_map(|row| row.get("size_bytes").and_then(Value::as_u64))
        .sum::<u64>();
    for row in entries {
        if used <= quota_bytes {
            break;
        }
        let id = row_string(&row, "id")?;
        let relative = row_string(&row, "relative_path")?;
        let path = checked_cache_path(directory, &relative)?;
        let size = row
            .get("size_bytes")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        if path.is_file() {
            fs::remove_file(&path).map_err(|error| error.to_string())?;
        }
        apply(
            database,
            vec![mutation(
                "cache_entries",
                RelationalMutationKind::Delete,
                Value::Null,
                Some(json!({ "id": id })),
            )],
        )?;
        used = used.saturating_sub(size);
    }
    Ok(())
}

fn checked_cache_path(directory: &Path, relative: &str) -> Result<PathBuf, String> {
    let path = Path::new(relative);
    if path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::Prefix(_)))
        || !path.starts_with("cache")
    {
        return Err("ตำแหน่ง cache ไม่ถูกต้อง".into());
    }
    Ok(directory.join(path))
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn v1_fixture_data_survives_upgrade_and_reopen() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("genesis-play");
        fs::create_dir_all(&root).unwrap();
        let storage = Storage::open(OpenOptions {
            path: root.to_string_lossy().to_string(),
            page_cache_mb: Some(32),
            read_only: Some(false),
            vector_dim: Some(256),
            retention: Some("frontier_only".into()),
        })
        .unwrap();
        storage
            .register_relational_schema(schema_package_v1())
            .unwrap();
        let mut track = crate::library::track(&dir.path().join("v1.wav"));
        track.id = "v1-track".into();
        track.favorite = true;
        track.play_count = 2;
        let mut values = track_values(dir.path(), &track).unwrap();
        for field in [
            "publication_id",
            "publication_plan_digest",
            "publication_state",
            "publication_row_digest",
        ] {
            values.as_object_mut().unwrap().remove(field);
        }
        storage
            .apply_relational_batch(RelationalMutationBatch {
                mutation_id: Uuid::new_v4().to_string(),
                namespace: NAMESPACE.into(),
                schema_version: 1,
                operations: vec![mutation(
                    "tracks",
                    RelationalMutationKind::Insert,
                    values,
                    None,
                )],
            })
            .unwrap();
        drop(storage);
        let loaded = read_catalog(dir.path()).unwrap();
        assert_eq!(loaded.tracks.len(), 1);
        assert_eq!(loaded.tracks[0].id, "v1-track");
        assert!(loaded.tracks[0].favorite);
        assert_eq!(loaded.tracks[0].play_count, 2);
        forget_database(dir.path());
        assert_eq!(read_catalog(dir.path()).unwrap().tracks[0].id, "v1-track");
        forget_database(dir.path());
    }

    #[test]
    fn genesis_catalog_settings_history_and_links_survive_reopen() {
        let dir = tempdir().unwrap();
        let mut b = crate::library::track(&dir.path().join("b.wav"));
        b.id = "b".into();
        b.title = "Beta".into();
        let mut a = crate::library::track(&dir.path().join("a.wav"));
        a.id = "a".into();
        a.title = "Alpha".into();
        add_track(dir.path(), &b).unwrap();
        add_track(dir.path(), &a).unwrap();
        set_favorite(dir.path(), "b", true).unwrap();
        record_listen(dir.path(), "b").unwrap();
        record_listen(dir.path(), "b").unwrap();
        update_cache_settings(dir.path(), true, 128 * 1024 * 1024).unwrap();
        let link = add_youtube_link(dir.path(), "https://youtu.be/example", "Example").unwrap();
        let before = serde_json::to_value(read_catalog(dir.path()).unwrap()).unwrap();
        let history = relink_rows(dir.path()).1;
        assert_eq!(history.len(), 2);
        forget_database(dir.path());
        let after = read_catalog(dir.path()).unwrap();
        assert_eq!(serde_json::to_value(&after).unwrap(), before);
        assert_eq!(
            after
                .tracks
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        assert_eq!(after.tracks[1].play_count, 2);
        assert!(after.tracks[1].favorite);
        assert_eq!(relink_rows(dir.path()).1.len(), 2);
        let settings = cache_settings(dir.path()).unwrap();
        assert!(settings.enabled);
        assert_eq!(settings.quota_bytes, 128 * 1024 * 1024);
        assert_eq!(youtube_link_url(dir.path(), &link.id).unwrap(), link.url);
        assert_eq!(youtube_links(dir.path()).unwrap().len(), 1);
        set_favorite(dir.path(), "b", false).unwrap();
        remove_youtube_link(dir.path(), &link.id).unwrap();
        forget_database(dir.path());
        assert!(!read_catalog(dir.path()).unwrap().tracks[1].favorite);
        assert!(youtube_links(dir.path()).unwrap().is_empty());
        assert!(youtube_link_url(dir.path(), &link.id).is_err());
        forget_database(dir.path());
    }

    #[test]
    fn listen_favorite_and_remove_batches_roll_back_on_invalid_mutation() {
        let dir = tempdir().unwrap();
        let mut track = crate::library::track(&dir.path().join("song.wav"));
        track.id = "song".into();
        add_track(dir.path(), &track).unwrap();
        record_listen(dir.path(), "song").unwrap();
        for operation in 0..3 {
            let before = relink_rows(dir.path());
            FAIL_NEXT_RELATIONAL_BATCH.with(|flag| flag.set(true));
            let result = match operation {
                0 => record_listen(dir.path(), "song").map(|_| ()),
                1 => set_favorite(dir.path(), "song", true),
                _ => remove_track(dir.path(), "song"),
            };
            assert!(result.is_err());
            assert_eq!(relink_rows(dir.path()), before);
        }
        forget_database(dir.path());
        assert_eq!(read_catalog(dir.path()).unwrap().tracks[0].play_count, 1);
        assert_eq!(relink_rows(dir.path()).1.len(), 1);
        forget_database(dir.path());
    }

    #[test]
    fn youtube_policy_accepts_only_official_https_authorities() {
        for host in [
            "youtube.com",
            "www.youtube.com",
            "m.youtube.com",
            "music.youtube.com",
            "youtu.be",
            "www.youtu.be",
        ] {
            assert!(
                is_official_youtube_url(&format!("https://{host}/watch?v=1")),
                "{host}"
            );
        }
        for url in [
            "http://youtube.com/watch",
            "https://youtube.com.evil.test/",
            "https://evil.test/youtube.com",
            "https://youtube.com@evil.test/",
            "https://user@youtube.com/",
            "https://youtube.com:443/",
            "not a url",
            "https://youtube.com/redirect?x=1",
        ] {
            assert!(!is_official_youtube_url(url), "{url}");
        }
        let dir = tempdir().unwrap();
        assert!(youtube_link_url(dir.path(), "unknown-id").is_err());
        forget_database(dir.path());
    }

    fn relink_fixture(directory: &Path) -> (Track, std::path::PathBuf) {
        let old = directory.join("missing.wav");
        let replacement = directory.join("replacement.wav");
        fs::write(&replacement, b"replacement content").unwrap();
        let mut track = crate::library::track(&old);
        track.id = "stable-linked-id".into();
        track.favorite = true;
        add_track(directory, &track).unwrap();
        (track, replacement)
    }

    fn relink_rows(directory: &Path) -> (Vec<Value>, Vec<Value>) {
        let database = open_database(directory).unwrap();
        let database = database.lock().unwrap();
        (
            raw_track_rows(&database).unwrap(),
            query_rows(
                &database,
                "play_history",
                &["id", "track_id", "played_at"],
                vec![],
                100,
            )
            .unwrap(),
        )
    }

    fn recovery_namespace_snapshot(directory: &Path) -> Vec<(String, Vec<Value>)> {
        let database = open_database(directory).unwrap();
        let database = database.lock().unwrap();
        let schema = database.get_relational_schema(NAMESPACE).unwrap().unwrap();
        let mut tables = schema
            .tables
            .into_iter()
            .map(|table| {
                let columns: Vec<_> = table
                    .columns
                    .iter()
                    .map(|column| column.name.as_str())
                    .collect();
                let mut rows =
                    query_rows(&database, &table.name, &columns, vec![], 100_000).unwrap();
                rows.sort_by_key(|row| row.to_string());
                (table.name, rows)
            })
            .collect::<Vec<_>>();
        tables.sort_by(|a, b| a.0.cmp(&b.0));
        tables
    }

    fn relink_for_test(
        directory: &Path,
        id: &str,
        path: &str,
        accept: bool,
    ) -> Result<Track, String> {
        relink_track(
            directory,
            id,
            path,
            accept,
            crate::media_validation::sha256_file,
            |_| Ok(()),
        )
    }

    #[test]
    fn relink_preserves_identity_favorite_listens_and_history() {
        let directory = tempdir().unwrap();
        let (original, replacement) = relink_fixture(directory.path());
        let played = record_listen(directory.path(), &original.id).unwrap();
        let before = relink_rows(directory.path());
        let result = relink_for_test(
            directory.path(),
            &original.id,
            replacement.to_str().unwrap(),
            false,
        )
        .unwrap();
        let after = relink_rows(directory.path());
        assert_eq!(result.id, original.id);
        assert!(result.favorite);
        assert_eq!(result.play_count, 1);
        assert_eq!(result.last_played_at, Some(played));
        assert!(!result.missing);
        assert_eq!(
            result.path,
            fs::canonicalize(&replacement).unwrap().to_string_lossy()
        );
        assert_eq!(after.1, before.1);
        let loaded = read_catalog(directory.path()).unwrap();
        assert_eq!(loaded.tracks[0].id, original.id);
        assert_eq!(
            fs::canonicalize(&loaded.tracks[0].path).unwrap(),
            fs::canonicalize(replacement).unwrap()
        );
    }

    #[test]
    fn relink_different_content_requires_consent_without_writing() {
        let directory = tempdir().unwrap();
        let (mut original, replacement) = relink_fixture(directory.path());
        original.content_hash = Some("old-hash".into());
        add_track(directory.path(), &original).unwrap();
        let before = relink_rows(directory.path());
        assert_eq!(
            relink_for_test(
                directory.path(),
                &original.id,
                replacement.to_str().unwrap(),
                false
            )
            .unwrap_err(),
            "relink:different-content"
        );
        assert_eq!(relink_rows(directory.path()), before);
        let result = relink_for_test(
            directory.path(),
            &original.id,
            replacement.to_str().unwrap(),
            true,
        )
        .unwrap();
        assert_eq!(
            result.content_hash,
            Some(crate::media_validation::sha256_file(&replacement).unwrap())
        );
    }

    #[test]
    fn relink_relational_batch_failure_keeps_row_unchanged() {
        let directory = tempdir().unwrap();
        let (original, replacement) = relink_fixture(directory.path());
        let before = relink_rows(directory.path());
        FAIL_NEXT_RELATIONAL_BATCH.with(|flag| flag.set(true));
        assert_eq!(
            relink_for_test(
                directory.path(),
                &original.id,
                replacement.to_str().unwrap(),
                false
            )
            .unwrap_err(),
            "relink:write-failed"
        );
        assert_eq!(relink_rows(directory.path()), before);
    }

    #[test]
    fn relink_rejects_invalid_paths_unknown_and_duplicate_without_writes() {
        let directory = tempdir().unwrap();
        let (original, replacement) = relink_fixture(directory.path());
        let invalid_extension = directory.path().join("file.txt");
        fs::write(&invalid_extension, b"not media").unwrap();
        let mut duplicate = crate::library::track(&fs::canonicalize(&replacement).unwrap());
        duplicate.id = "another-id".into();
        duplicate.title = "Existing".into();
        add_track(directory.path(), &duplicate).unwrap();
        let before = relink_rows(directory.path());
        let cases = [
            (original.id.as_str(), "relative.wav", "relink:invalid-path"),
            (
                original.id.as_str(),
                "\\\\server\\share\\file.wav",
                "relink:not-local",
            ),
            (
                original.id.as_str(),
                "//server/share/file.wav",
                "relink:not-local",
            ),
            (
                original.id.as_str(),
                "\\\\?\\C:\\file.wav",
                "relink:not-local",
            ),
            (
                original.id.as_str(),
                directory.path().to_str().unwrap(),
                "relink:not-a-file",
            ),
            (
                original.id.as_str(),
                invalid_extension.to_str().unwrap(),
                "relink:unsupported-type",
            ),
            (
                "unknown-id",
                replacement.to_str().unwrap(),
                "relink:unknown-track",
            ),
            (
                original.id.as_str(),
                replacement.to_str().unwrap(),
                "relink:duplicate:Existing",
            ),
        ];
        for (id, path, expected) in cases {
            assert_eq!(
                relink_for_test(directory.path(), id, path, false).unwrap_err(),
                expected,
                "{path}"
            );
            assert_eq!(relink_rows(directory.path()), before, "{path}");
        }
    }

    #[test]
    fn relink_managed_track_is_unsupported_even_for_different_content() {
        let directory = tempdir().unwrap();
        let prepared = prepared_fixture(directory.path());
        let managed = publish_prepared(directory.path(), &prepared).unwrap();
        let replacement = directory.path().join("different.mp3");
        fs::write(&replacement, b"different content").unwrap();
        let before = relink_rows(directory.path());
        assert_eq!(
            relink_for_test(
                directory.path(),
                &managed.id,
                replacement.to_str().unwrap(),
                false
            )
            .unwrap_err(),
            "relink:managed-unsupported"
        );
        assert_eq!(relink_rows(directory.path()), before);
        remove_track(directory.path(), &managed.id).unwrap();
        let retired = relink_rows(directory.path());
        assert_eq!(
            relink_for_test(
                directory.path(),
                &managed.id,
                replacement.to_str().unwrap(),
                false
            )
            .unwrap_err(),
            "relink:retired-track"
        );
        assert_eq!(relink_rows(directory.path()), retired);
    }

    fn prepared_fixture(directory: &Path) -> crate::local_media_store::PreparedPublicationV1 {
        let source = directory.join("fixture.mp3");
        fs::write(&source, b"a complete immutable audio object").unwrap();
        let publication_id = format!("test-{}", Uuid::new_v4().simple());
        let staged =
            crate::local_media_store::stage_local_file(directory, &publication_id, &source)
                .unwrap();
        let object = crate::local_media_store::finalize_object(directory, &staged).unwrap();
        let track = Track {
            kind: crate::library::MediaKind::Audio,
            id: format!("offline:{}", object.whole_sha256),
            path: String::new(),
            title: "fixture".into(),
            artist: Some("tester".into()),
            album: None,
            duration: Some(2.0),
            missing: false,
            source_kind: "user".into(),
            storage_kind: "managed".into(),
            source_path: Some(source.to_string_lossy().to_string()),
            content_hash: Some(object.whole_sha256.clone()),
            favorite: false,
            play_count: 0,
            last_played_at: None,
        };
        crate::local_media_store::prepare_publication(directory, object, track).unwrap()
    }

    fn prepared_import_fixture(
        directory: &Path,
        source: &Path,
        publication_id: &str,
    ) -> crate::local_media_store::PreparedPublicationV1 {
        let staged =
            crate::local_media_store::stage_local_file(directory, publication_id, source).unwrap();
        let object = crate::local_media_store::finalize_object(directory, &staged).unwrap();
        let track = Track {
            kind: crate::library::MediaKind::Audio,
            id: format!("offline:{}", object.whole_sha256),
            path: directory
                .join(&object.relative_path)
                .to_string_lossy()
                .to_string(),
            title: "same-file import".into(),
            artist: Some("tester".into()),
            album: None,
            duration: Some(2.0),
            missing: false,
            source_kind: "user".into(),
            storage_kind: "managed".into(),
            source_path: Some(source.to_string_lossy().to_string()),
            content_hash: Some(object.whole_sha256.clone()),
            favorite: false,
            play_count: 0,
            last_played_at: None,
        };
        crate::local_media_store::prepare_publication(directory, object, track).unwrap()
    }

    fn recovery_fixture(directory: &Path) -> (Track, std::path::PathBuf, std::path::PathBuf) {
        let prepared = prepared_fixture(directory);
        let object = directory.join(&prepared.object_receipt.relative_path);
        let source = directory.join("fixture.mp3");
        let track = publish_prepared(directory, &prepared).unwrap();
        (track, source, object)
    }

    fn journal_snapshot(directory: &Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
        let root = directory.join("media/publications");
        let mut files: Vec<_> = fs::read_dir(root)
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path().join("journal.jsonl");
                (path.clone(), fs::read(path).unwrap())
            })
            .collect();
        files.sort_by(|a, b| a.0.cmp(&b.0));
        files
    }

    fn media_snapshot(directory: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
        fn visit(root: &Path, path: &Path, result: &mut Vec<(PathBuf, Option<Vec<u8>>)>) {
            if !path.exists() {
                return;
            }
            for entry in fs::read_dir(path).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    result.push((path.strip_prefix(root).unwrap().to_path_buf(), None));
                    visit(root, &path, result);
                } else {
                    result.push((
                        path.strip_prefix(root).unwrap().to_path_buf(),
                        Some(fs::read(path).unwrap()),
                    ));
                }
            }
        }
        let root = directory.join("media");
        let mut result = Vec::new();
        visit(&root, &root, &mut result);
        result.sort_by(|a, b| a.0.cmp(&b.0));
        result
    }

    #[test]
    fn recovery_excludes_every_nonrecoverable_hidden_class_without_writes() {
        use sha2::{Digest, Sha256};
        for case in [
            "no publication_id",
            "retired publication",
            "missing journal",
            "no receipt",
            "invalid receipt checksum",
            "row-set conflict",
        ] {
            let dir = tempdir().unwrap();
            let prepared = prepared_fixture(dir.path());
            let track = publish_prepared(dir.path(), &prepared).unwrap();
            let source = dir.path().join("fixture.mp3");
            let object = dir.path().join(&prepared.object_receipt.relative_path);
            fs::remove_file(object).unwrap();
            let journal = journal_snapshot(dir.path()).remove(0).0;
            match case {
                "no publication_id" | "row-set conflict" => {
                    let db = open_database(dir.path()).unwrap();
                    let db = db.lock().unwrap();
                    let mut row = raw_track_rows(&db).unwrap().remove(0);
                    if case == "no publication_id" {
                        row["publication_id"] = Value::Null;
                    } else {
                        row["title"] = json!("conflicting title");
                    }
                    apply(
                        &db,
                        vec![mutation(
                            "tracks",
                            RelationalMutationKind::Upsert,
                            row,
                            None,
                        )],
                    )
                    .unwrap();
                }
                "retired publication" => {
                    let db = open_database(dir.path()).unwrap();
                    let db = db.lock().unwrap();
                    apply(&db, vec![mutation("track_retirements", RelationalMutationKind::Upsert,
                        json!({"id": prepared.plan.publication_id, "track_id": track.id, "content_hash": track.content_hash, "retired_at": 1}), None)]).unwrap();
                }
                "missing journal" => {
                    fs::remove_file(&journal).unwrap();
                }
                "no receipt" => {
                    let text = fs::read_to_string(&journal).unwrap();
                    fs::write(&journal, format!("{}\n", text.lines().next().unwrap())).unwrap();
                }
                "invalid receipt checksum" => {
                    let text = fs::read_to_string(&journal).unwrap();
                    let mut lines = text.lines();
                    let first = lines.next().unwrap();
                    let mut line: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
                    line["event"]["receipt"]["checksum"] = json!("0".repeat(64));
                    let payload = json!({"version": line["version"], "sequence": line["sequence"], "publicationId": line["publicationId"], "event": line["event"]});
                    let digest = Sha256::digest(serde_json::to_vec(&payload).unwrap());
                    line["checksum"] = json!(digest
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect::<String>());
                    fs::write(&journal, format!("{first}\n{line}\n")).unwrap();
                    assert_eq!(
                        crate::local_media_store::load_publication(
                            dir.path(),
                            &prepared.plan.publication_id
                        )
                        .unwrap_err(),
                        "PUBLICATION_RECEIPT_CHECKSUM_MISMATCH"
                    );
                }
                _ => unreachable!(),
            }
            let rows = recovery_namespace_snapshot(dir.path());
            let media = media_snapshot(dir.path());
            assert!(
                list_damaged_tracks(dir.path()).unwrap().is_empty(),
                "{case}"
            );
            assert_eq!(
                restore_managed_track(dir.path(), &track.id, source.to_str().unwrap(), |_| Ok(()))
                    .unwrap_err(),
                "recovery:not-recoverable",
                "{case}"
            );
            assert_eq!(recovery_namespace_snapshot(dir.path()), rows, "{case}");
            assert_eq!(media_snapshot(dir.path()), media, "{case}");
        }
    }

    #[test]
    fn startup_survives_damaged_committed_object_and_offers_repair() {
        for damaged_bytes in [None, Some(b"corrupt bytes".as_slice())] {
            let dir = tempdir().unwrap();
            let (track, source, object) = recovery_fixture(dir.path());
            let neighbor_source = dir.path().join("neighbor.mp3");
            fs::write(&neighbor_source, b"another complete audio object").unwrap();
            let neighbor =
                prepared_import_fixture(dir.path(), &neighbor_source, "test-healthy-neighbor");
            let neighbor = publish_prepared(dir.path(), &neighbor).unwrap();
            set_favorite(dir.path(), &track.id, true).unwrap();
            initialize_catalog(dir.path()).unwrap();
            match damaged_bytes {
                None => fs::remove_file(&object).unwrap(),
                Some(bytes) => fs::write(&object, bytes).unwrap(),
            }
            let rows = recovery_namespace_snapshot(dir.path());
            let journals = journal_snapshot(dir.path());
            forget_database(dir.path());

            let started =
                initialize_catalog(dir.path()).expect("one damaged object must not stop startup");

            assert_eq!(started.tracks.len(), 1);
            assert_eq!(started.tracks[0].id, neighbor.id);
            assert_eq!(list_damaged_tracks(dir.path()).unwrap().len(), 1);
            assert_eq!(recovery_namespace_snapshot(dir.path()), rows);
            assert_eq!(journal_snapshot(dir.path()), journals);

            let restored =
                restore_managed_track(dir.path(), &track.id, source.to_str().unwrap(), |_| Ok(()))
                    .unwrap();
            assert!(restored.favorite);
            forget_database(dir.path());
            assert_eq!(initialize_catalog(dir.path()).unwrap().tracks.len(), 2);
        }
    }

    #[test]
    fn startup_defers_uncommitted_publication_until_its_object_returns() {
        let dir = tempdir().unwrap();
        let prepared = prepared_fixture(dir.path());
        let object = dir.path().join(&prepared.object_receipt.relative_path);
        let bytes = fs::read(&object).unwrap();
        fs::remove_file(&object).unwrap();
        let journals = journal_snapshot(dir.path());

        let started =
            initialize_catalog(dir.path()).expect("an unfinished import must not stop startup");

        assert!(started.tracks.is_empty());
        assert_eq!(journal_snapshot(dir.path()), journals);
        fs::write(&object, bytes).unwrap();
        forget_database(dir.path());
        assert_eq!(initialize_catalog(dir.path()).unwrap().tracks.len(), 1);
    }

    #[test]
    fn startup_survives_unreadable_publication_journal() {
        let dir = tempdir().unwrap();
        let (_track, _source, object) = recovery_fixture(dir.path());
        initialize_catalog(dir.path()).unwrap();
        let journal = journal_snapshot(dir.path()).remove(0).0;
        let text = fs::read_to_string(&journal).unwrap();
        fs::write(
            &journal,
            format!("{}\nnot json\n", text.lines().next().unwrap()),
        )
        .unwrap();
        let rows = recovery_namespace_snapshot(dir.path());
        let journals = journal_snapshot(dir.path());
        forget_database(dir.path());

        let started =
            initialize_catalog(dir.path()).expect("one unreadable journal must not stop startup");

        assert!(started.tracks.is_empty());
        assert!(object.is_file());
        assert_eq!(recovery_namespace_snapshot(dir.path()), rows);
        assert_eq!(journal_snapshot(dir.path()), journals);
    }

    #[test]
    fn hidden_damaged_row_survives_catalog_replacement() {
        let dir = tempdir().unwrap();
        let (track, source, object) = recovery_fixture(dir.path());
        set_favorite(dir.path(), &track.id, true).unwrap();
        fs::remove_file(&object).unwrap();
        forget_database(dir.path());
        let started = initialize_catalog(dir.path()).unwrap();

        replace_catalog(dir.path(), &started).unwrap();

        forget_database(dir.path());
        initialize_catalog(dir.path()).unwrap();
        assert_eq!(list_damaged_tracks(dir.path()).unwrap().len(), 1);
        let restored =
            restore_managed_track(dir.path(), &track.id, source.to_str().unwrap(), |_| Ok(()))
                .unwrap();
        assert!(restored.favorite);
    }

    #[test]
    fn reimport_beside_unreadable_journal_does_not_stop_next_start() {
        let dir = tempdir().unwrap();
        let (_track, source, _object) = recovery_fixture(dir.path());
        let journal = journal_snapshot(dir.path()).remove(0).0;
        let text = fs::read_to_string(&journal).unwrap();
        fs::write(
            &journal,
            format!("{}\nnot json\n", text.lines().next().unwrap()),
        )
        .unwrap();
        let copy = dir.path().join("copy.mp3");
        fs::copy(&source, &copy).unwrap();
        let again = prepared_import_fixture(dir.path(), &copy, "test-reimport");
        assert!(publish_prepared(dir.path(), &again).is_err());
        forget_database(dir.path());

        initialize_catalog(dir.path()).expect("a conflicting import must not stop startup");
    }

    #[test]
    fn reimport_after_unfinished_import_does_not_stop_next_start() {
        let dir = tempdir().unwrap();
        let unfinished = prepared_fixture(dir.path());
        fs::remove_file(dir.path().join(&unfinished.object_receipt.relative_path)).unwrap();
        let copy = dir.path().join("copy.mp3");
        fs::copy(dir.path().join("fixture.mp3"), &copy).unwrap();
        let again = prepared_import_fixture(dir.path(), &copy, "test-reimport");
        publish_prepared(dir.path(), &again).unwrap();
        forget_database(dir.path());

        let started = initialize_catalog(dir.path())
            .expect("an older unfinished import must not stop startup");

        assert_eq!(started.tracks.len(), 1);
    }

    #[test]
    fn reimported_song_stays_repairable_after_its_earlier_removal() {
        let dir = tempdir().unwrap();
        let (first, source, object) = recovery_fixture(dir.path());
        remove_track(dir.path(), &first.id).unwrap();
        let again = prepared_import_fixture(dir.path(), &source, "test-reimport");
        let track = publish_prepared(dir.path(), &again).unwrap();
        assert_eq!(track.id, first.id);
        set_favorite(dir.path(), &track.id, true).unwrap();
        fs::remove_file(&object).unwrap();
        forget_database(dir.path());
        let started = initialize_catalog(dir.path()).unwrap();

        replace_catalog(dir.path(), &started).unwrap();

        assert_eq!(list_damaged_tracks(dir.path()).unwrap().len(), 1);
        let restored =
            restore_managed_track(dir.path(), &track.id, source.to_str().unwrap(), |_| Ok(()))
                .unwrap();
        assert!(restored.favorite);
    }

    #[test]
    fn replacement_counts_hidden_rows_toward_the_library_limit() {
        let dir = tempdir().unwrap();
        let (_track, _source, object) = recovery_fixture(dir.path());
        fs::remove_file(&object).unwrap();
        let tracks = (0..MAX_TRACKS)
            .map(|index| {
                let mut track = crate::library::track(&dir.path().join(format!("{index}.wav")));
                track.id = format!("limit-{index}");
                track
            })
            .collect();
        let rows = recovery_namespace_snapshot(dir.path());

        let error = replace_catalog(dir.path(), &Library { version: 1, tracks }).unwrap_err();

        assert!(error.contains("10,000"), "{error}");
        assert_eq!(recovery_namespace_snapshot(dir.path()), rows);
    }

    #[test]
    fn recovery_missing_preserves_rows_history_and_journals() {
        let dir = tempdir().unwrap();
        let (track, source, object) = recovery_fixture(dir.path());
        set_favorite(dir.path(), &track.id, true).unwrap();
        let played = record_listen(dir.path(), &track.id).unwrap();
        let rows = recovery_namespace_snapshot(dir.path());
        let journals = journal_snapshot(dir.path());
        fs::remove_file(&object).unwrap();
        let damaged = list_damaged_tracks(dir.path()).unwrap();
        assert_eq!(damaged.len(), 1);
        assert_eq!(damaged[0].reason, "missing");
        assert!(read_catalog(dir.path()).unwrap().tracks.is_empty());
        let result =
            restore_managed_track(dir.path(), &track.id, source.to_str().unwrap(), |_| Ok(()))
                .unwrap();
        assert_eq!(result.id, track.id);
        assert!(result.favorite);
        assert_eq!(result.play_count, 1);
        assert_eq!(result.last_played_at, Some(played));
        assert_eq!(recovery_namespace_snapshot(dir.path()), rows);
        assert_eq!(journal_snapshot(dir.path()), journals);
        assert_eq!(read_catalog(dir.path()).unwrap().tracks.len(), 1);
        assert!(list_damaged_tracks(dir.path()).unwrap().is_empty());
    }

    #[test]
    fn recovery_corrupt_quarantines_original_and_restores_bytes() {
        let dir = tempdir().unwrap();
        let (track, source, object) = recovery_fixture(dir.path());
        fs::write(&object, b"corrupt bytes").unwrap();
        assert_eq!(
            list_damaged_tracks(dir.path()).unwrap()[0].reason,
            "corrupt"
        );
        restore_managed_track(dir.path(), &track.id, source.to_str().unwrap(), |_| Ok(())).unwrap();
        assert_eq!(fs::read(&object).unwrap(), fs::read(source).unwrap());
        let entries: Vec<_> = fs::read_dir(dir.path().join("media/quarantine"))
            .unwrap()
            .collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            fs::read(entries[0].as_ref().unwrap().path()).unwrap(),
            b"corrupt bytes"
        );
        assert_eq!(read_catalog(dir.path()).unwrap().tracks.len(), 1);
    }

    #[test]
    fn reimport_repairs_damaged_managed_row_without_changing_records() {
        let dir = tempdir().unwrap();
        let (track, source, object) = recovery_fixture(dir.path());
        set_favorite(dir.path(), &track.id, true).unwrap();
        let played = record_listen(dir.path(), &track.id).unwrap();
        fs::remove_file(&object).unwrap();
        let rows = recovery_namespace_snapshot(dir.path());
        let journals = journal_snapshot(dir.path());
        let source_path = source.to_string_lossy().to_string();
        let publication_id =
            crate::local_media_store::publication_id_for_import(&source_path, &source).unwrap();
        let staged =
            crate::local_media_store::stage_local_file(dir.path(), &publication_id, &source)
                .unwrap();
        let repaired = crate::library::repair_imported_managed_track(
            dir.path(),
            &source,
            &publication_id,
            &staged.manifest.whole_sha256,
            |_| Ok(()),
        )
        .unwrap()
        .unwrap();
        assert_eq!(repaired.id, track.id);
        assert!(repaired.favorite);
        assert_eq!(repaired.play_count, 1);
        assert_eq!(repaired.last_played_at, Some(played));
        assert_eq!(fs::read(&object).unwrap(), fs::read(&source).unwrap());
        assert_eq!(recovery_namespace_snapshot(dir.path()), rows);
        assert_eq!(journal_snapshot(dir.path()), journals);
        assert_eq!(read_catalog(dir.path()).unwrap().tracks[0].id, track.id);
    }

    #[test]
    fn recovery_mismatch_writes_nothing() {
        let dir = tempdir().unwrap();
        let (track, _, object) = recovery_fixture(dir.path());
        fs::write(&object, b"corrupt bytes").unwrap();
        let other = dir.path().join("different.mp3");
        fs::write(&other, b"different").unwrap();
        let rows = relink_rows(dir.path());
        let journals = journal_snapshot(dir.path());
        assert_eq!(
            restore_managed_track(dir.path(), &track.id, other.to_str().unwrap(), |_| Ok(()))
                .unwrap_err(),
            "recovery:content-mismatch"
        );
        assert_eq!(fs::read(object).unwrap(), b"corrupt bytes");
        assert!(!dir.path().join("media/quarantine").exists());
        assert_eq!(relink_rows(dir.path()), rows);
        assert_eq!(journal_snapshot(dir.path()), journals);
    }

    #[test]
    fn recovery_failure_after_quarantine_restores_original() {
        let dir = tempdir().unwrap();
        let (track, source, object) = recovery_fixture(dir.path());
        fs::write(&object, b"corrupt bytes").unwrap();
        assert_eq!(
            restore_managed_track(dir.path(), &track.id, source.to_str().unwrap(), |_| Err(
                "injected".into()
            ))
            .unwrap_err(),
            "recovery:write-failed"
        );
        assert_eq!(fs::read(object).unwrap(), b"corrupt bytes");
        assert!(read_catalog(dir.path()).unwrap().tracks.is_empty());
        assert_eq!(
            list_damaged_tracks(dir.path()).unwrap()[0].reason,
            "corrupt"
        );
    }

    #[test]
    fn recovery_uncommitted_and_retired_are_ineligible() {
        let dir = tempdir().unwrap();
        let prepared = prepared_fixture(dir.path());
        inject_publication_failpoint(PublicationFailpoint::AfterGenesisReadbackBeforeReceipt);
        assert!(publish_prepared(dir.path(), &prepared).is_err());
        let source = dir.path().join("fixture.mp3");
        assert!(list_damaged_tracks(dir.path()).unwrap().is_empty());
        assert_eq!(
            restore_managed_track(
                dir.path(),
                &prepared.track.id,
                source.to_str().unwrap(),
                |_| Ok(())
            )
            .unwrap_err(),
            "recovery:not-recoverable"
        );
        // Commit and then retire the same publication.
        publish_prepared(dir.path(), &prepared).unwrap();
        remove_track(dir.path(), &prepared.track.id).unwrap();
        assert!(list_damaged_tracks(dir.path()).unwrap().is_empty());
        assert_eq!(
            restore_managed_track(
                dir.path(),
                &prepared.track.id,
                source.to_str().unwrap(),
                |_| Ok(())
            )
            .unwrap_err(),
            "recovery:not-recoverable"
        );
    }

    #[test]
    fn new_database_registers_v1_then_upgrades_to_v3() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("genesis-play");
        fs::create_dir_all(&root).unwrap();
        let storage = Storage::open(OpenOptions {
            path: root.to_string_lossy().to_string(),
            page_cache_mb: Some(32),
            read_only: Some(false),
            vector_dim: Some(256),
            retention: Some("frontier_only".into()),
        })
        .unwrap();
        storage
            .register_relational_schema(schema_package_v1())
            .unwrap();
        drop(storage);

        let database = open_database(directory.path()).unwrap();
        let database = database.lock().unwrap();
        assert_eq!(
            database
                .get_relational_schema(NAMESPACE)
                .unwrap()
                .unwrap()
                .schema_version,
            3
        );
    }

    #[test]
    fn existing_v2_database_upgrades_to_a_writable_retirement_schema() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("genesis-play");
        fs::create_dir_all(&root).unwrap();
        let storage = Storage::open(OpenOptions {
            path: root.to_string_lossy().to_string(),
            page_cache_mb: Some(32),
            read_only: Some(false),
            vector_dim: Some(256),
            retention: Some("frontier_only".into()),
        })
        .unwrap();
        storage
            .register_relational_schema(schema_package_v1())
            .unwrap();
        storage
            .register_relational_schema(schema_package_v2())
            .unwrap();
        drop(storage);

        let database = open_database(directory.path()).unwrap();
        let database = database.lock().unwrap();
        assert_eq!(
            database
                .get_relational_schema(NAMESPACE)
                .unwrap()
                .unwrap()
                .schema_version,
            3
        );
        apply(
            &database,
            vec![mutation(
                "track_retirements",
                RelationalMutationKind::Upsert,
                json!({
                    "id": "retired-publication",
                    "track_id": "track:1",
                    "content_hash": Value::Null,
                    "retired_at": now_millis(),
                }),
                None,
            )],
        )
        .unwrap();
        assert!(publication_is_retired(&database, "retired-publication").unwrap());
    }

    #[test]
    fn removed_publication_stays_absent_after_restart_without_deleting_object_bytes() {
        let directory = tempdir().unwrap();
        let prepared = prepared_fixture(directory.path());
        let object_path = directory
            .path()
            .join(&prepared.object_receipt.relative_path);
        let track = publish_prepared(directory.path(), &prepared).unwrap();
        assert_eq!(track.id, prepared.track.id);
        assert!(object_path.is_file());

        remove_track(directory.path(), &track.id).unwrap();
        assert!(read_catalog(directory.path()).unwrap().tracks.is_empty());
        assert!(
            object_path.is_file(),
            "retiring a track preserves its object"
        );
        assert!(publication_is_retired(
            &open_database(directory.path()).unwrap().lock().unwrap(),
            &prepared.plan.publication_id,
        )
        .unwrap());
        assert_eq!(
            publish_prepared(directory.path(), &prepared).unwrap_err(),
            "PUBLICATION_RETIRED"
        );

        forget_database(directory.path());
        let recovered = initialize_catalog(directory.path()).unwrap();
        assert!(recovered.tracks.is_empty());
        assert!(object_path.is_file());
        let journal = crate::local_media_store::load_publication(
            directory.path(),
            &prepared.plan.publication_id,
        )
        .unwrap()
        .unwrap();
        assert!(journal.commit_receipt.is_some());
    }

    #[test]
    fn generated_wav_uses_managed_import_publication_path() {
        // tempdir uses the process TEMP, set to the owned lane for this run.
        let directory = tempdir().unwrap();
        let source = directory.path().join("generated.wav");
        let samples = vec![0u8; 16_000]; // 0.5 seconds, mono 16-bit PCM at 16 kHz
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36u32 + samples.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&16_000u32.to_le_bytes());
        wav.extend_from_slice(&32_000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(samples.len() as u32).to_le_bytes());
        wav.extend_from_slice(&samples);
        fs::write(&source, &wav).unwrap();
        let source_path = source.to_string_lossy().to_string();
        let id =
            crate::local_media_store::publication_id_for_import(&source_path, &source).unwrap();
        let prepared = prepared_import_fixture(directory.path(), &source, &id);
        let imported = publish_prepared(directory.path(), &prepared).unwrap();
        assert_eq!(fs::read(&imported.path).unwrap(), wav);
        assert_eq!(
            read_catalog(directory.path()).unwrap().tracks[0].id,
            imported.id
        );
    }

    #[test]
    fn same_file_reimport_uses_a_new_generation_and_becomes_visible() {
        let directory = tempdir().unwrap();
        let source = directory.path().join("repeat.mp3");
        fs::write(&source, b"same media bytes after removal").unwrap();
        let source_path = source.to_string_lossy().to_string();
        let old_id =
            crate::local_media_store::publication_id_for_import(&source_path, &source).unwrap();
        let old = prepared_import_fixture(directory.path(), &source, &old_id);
        let removed = publish_prepared(directory.path(), &old).unwrap();
        remove_track(directory.path(), &removed.id).unwrap();
        assert!(read_catalog(directory.path()).unwrap().tracks.is_empty());

        let new_id =
            crate::local_media_store::publication_id_for_import(&source_path, &source).unwrap();
        assert_ne!(old_id, new_id);
        let fresh = prepared_import_fixture(directory.path(), &source, &new_id);
        let reimported = publish_prepared(directory.path(), &fresh).unwrap();

        assert_eq!(reimported.id, removed.id);
        replace_catalog(
            directory.path(),
            &Library {
                version: 1,
                tracks: vec![reimported.clone()],
            },
        )
        .unwrap();
        let visible = read_catalog(directory.path()).unwrap();
        assert_eq!(visible.tracks.len(), 1);
        assert_eq!(visible.tracks[0].id, reimported.id);
        assert!(publication_is_retired(
            &open_database(directory.path()).unwrap().lock().unwrap(),
            &old_id,
        )
        .unwrap());
        assert!(!publication_is_retired(
            &open_database(directory.path()).unwrap().lock().unwrap(),
            &new_id,
        )
        .unwrap());
    }

    #[test]
    fn replace_catalog_retirement_survives_restart_and_reconciliation() {
        let directory = tempdir().unwrap();
        let prepared = prepared_fixture(directory.path());
        let object_path = directory
            .path()
            .join(&prepared.object_receipt.relative_path);
        publish_prepared(directory.path(), &prepared).unwrap();

        replace_catalog(
            directory.path(),
            &Library {
                version: 1,
                tracks: Vec::new(),
            },
        )
        .unwrap();
        assert!(read_catalog(directory.path()).unwrap().tracks.is_empty());
        assert!(object_path.is_file());

        forget_database(directory.path());
        assert!(initialize_catalog(directory.path())
            .unwrap()
            .tracks
            .is_empty());
        assert!(object_path.is_file());
        assert!(publication_is_retired(
            &open_database(directory.path()).unwrap().lock().unwrap(),
            &prepared.plan.publication_id,
        )
        .unwrap());
    }

    #[test]
    fn stale_catalog_replacement_cannot_restore_retired_track_id() {
        let directory = tempdir().unwrap();
        let prepared = prepared_fixture(directory.path());
        let object_path = directory
            .path()
            .join(&prepared.object_receipt.relative_path);
        let published = publish_prepared(directory.path(), &prepared).unwrap();
        remove_track(directory.path(), &published.id).unwrap();
        assert!(read_catalog(directory.path()).unwrap().tracks.is_empty());

        replace_catalog(
            directory.path(),
            &Library {
                version: 1,
                tracks: vec![published.clone()],
            },
        )
        .unwrap();
        assert!(read_catalog(directory.path()).unwrap().tracks.is_empty());
        assert!(
            raw_track_rows(&open_database(directory.path()).unwrap().lock().unwrap())
                .unwrap()
                .is_empty()
        );
        assert!(object_path.is_file());

        forget_database(directory.path());
        assert!(initialize_catalog(directory.path())
            .unwrap()
            .tracks
            .is_empty());
        assert!(object_path.is_file());
    }

    #[test]
    fn legacy_catalog_migration_does_not_resurrect_retired_publication() {
        let directory = tempdir().unwrap();
        let prepared = prepared_fixture(directory.path());
        let object_path = directory
            .path()
            .join(&prepared.object_receipt.relative_path);
        let published = publish_prepared(directory.path(), &prepared).unwrap();
        remove_track(directory.path(), &published.id).unwrap();
        fs::write(
            directory.path().join(LEGACY_FILE),
            serde_json::to_vec(&Library {
                version: 1,
                tracks: vec![published.clone()],
            })
            .unwrap(),
        )
        .unwrap();

        let migrated = initialize_catalog(directory.path()).unwrap();
        assert!(migrated.tracks.is_empty());
        assert!(object_path.is_file());
        assert!(publication_is_retired(
            &open_database(directory.path()).unwrap().lock().unwrap(),
            &prepared.plan.publication_id,
        )
        .unwrap());

        forget_database(directory.path());
        let restarted = initialize_catalog(directory.path()).unwrap();
        assert!(restarted.tracks.is_empty());
        assert!(object_path.is_file());
    }

    #[test]
    fn partial_genesis_row_is_hidden_then_recovered_after_database_restart() {
        let directory = tempdir().unwrap();
        let prepared = prepared_fixture(directory.path());
        let database = open_database(directory.path()).unwrap();
        {
            let database = database.lock().unwrap();
            apply(
                &database,
                vec![mutation(
                    "tracks",
                    RelationalMutationKind::Upsert,
                    track_values_with_publication(
                        directory.path(),
                        &prepared.track,
                        &prepared.publication,
                    )
                    .unwrap(),
                    None,
                )],
            )
            .unwrap();
            assert!(read_catalog_from(&database, directory.path())
                .unwrap()
                .tracks
                .is_empty());
        }
        drop(database);
        forget_database(directory.path());

        let recovered = initialize_catalog(directory.path()).unwrap();
        assert_eq!(recovered.tracks.len(), 1);
        assert_eq!(recovered.tracks[0].id, prepared.track.id);
        let journal = crate::local_media_store::load_publication(
            directory.path(),
            &prepared.plan.publication_id,
        )
        .unwrap()
        .unwrap();
        assert!(journal.commit_receipt.is_some());
        crate::local_media_store::verify_prepared_object(directory.path(), &journal).unwrap();
    }

    #[test]
    fn failure_after_genesis_readback_before_receipt_stays_hidden_then_startup_reconciles() {
        let directory = tempdir().unwrap();
        let prepared = prepared_fixture(directory.path());
        inject_publication_failpoint(PublicationFailpoint::AfterGenesisReadbackBeforeReceipt);

        let error = publish_prepared(directory.path(), &prepared).unwrap_err();
        assert_eq!(error, "INJECTED_AFTER_GENESIS_READBACK_BEFORE_RECEIPT");
        assert!(read_catalog(directory.path()).unwrap().tracks.is_empty());
        let journal = crate::local_media_store::load_publication(
            directory.path(),
            &prepared.plan.publication_id,
        )
        .unwrap()
        .unwrap();
        assert!(journal.commit_receipt.is_none());

        let recovered = initialize_catalog(directory.path()).unwrap();
        assert_eq!(recovered.tracks.len(), 1);
        assert_eq!(recovered.tracks[0].id, prepared.track.id);
        let committed = crate::local_media_store::load_publication(
            directory.path(),
            &prepared.plan.publication_id,
        )
        .unwrap()
        .unwrap();
        let receipt = committed.commit_receipt.unwrap();
        assert_eq!(
            publish_prepared(directory.path(), &prepared).unwrap().id,
            prepared.track.id
        );
        assert_eq!(
            crate::local_media_store::load_publication(
                directory.path(),
                &prepared.plan.publication_id
            )
            .unwrap()
            .unwrap()
            .commit_receipt,
            Some(receipt)
        );
    }

    #[test]
    fn receipt_append_failure_stays_hidden_then_same_id_retry_reconciles() {
        let directory = tempdir().unwrap();
        let prepared = prepared_fixture(directory.path());
        crate::local_media_store::inject_receipt_append_failpoint(
            crate::local_media_store::ReceiptAppendFailpoint::BeforeDurableWrite,
        );

        let error = publish_prepared(directory.path(), &prepared).unwrap_err();
        assert!(error.contains("INJECTED_RECEIPT_APPEND_FAILURE: before durable write"));
        assert!(read_catalog(directory.path()).unwrap().tracks.is_empty());
        assert!(crate::local_media_store::load_publication(
            directory.path(),
            &prepared.plan.publication_id
        )
        .unwrap()
        .unwrap()
        .commit_receipt
        .is_none());

        assert_eq!(
            publish_prepared(directory.path(), &prepared).unwrap().id,
            prepared.track.id
        );
        let visible = read_catalog(directory.path()).unwrap();
        assert_eq!(visible.tracks.len(), 1);
        assert_eq!(visible.tracks[0].id, prepared.track.id);
        assert!(crate::local_media_store::load_publication(
            directory.path(),
            &prepared.plan.publication_id
        )
        .unwrap()
        .unwrap()
        .commit_receipt
        .is_some());
    }

    #[test]
    fn durable_receipt_with_ambiguous_append_readback_is_visible_and_retry_is_idempotent() {
        let directory = tempdir().unwrap();
        let prepared = prepared_fixture(directory.path());
        crate::local_media_store::inject_receipt_append_failpoint(
            crate::local_media_store::ReceiptAppendFailpoint::AfterDurableWriteBeforeReadback,
        );

        let error = publish_prepared(directory.path(), &prepared).unwrap_err();
        assert!(
            error.contains("INJECTED_RECEIPT_APPEND_FAILURE: after durable write before readback")
        );
        let committed = crate::local_media_store::load_publication(
            directory.path(),
            &prepared.plan.publication_id,
        )
        .unwrap()
        .unwrap();
        let receipt = committed
            .commit_receipt
            .expect("durable receipt survives caller ambiguity");
        let visible = read_catalog(directory.path()).unwrap();
        assert_eq!(visible.tracks.len(), 1);
        assert_eq!(visible.tracks[0].id, prepared.track.id);

        assert_eq!(
            publish_prepared(directory.path(), &prepared).unwrap().id,
            prepared.track.id
        );
        let recovered = initialize_catalog(directory.path()).unwrap();
        assert_eq!(recovered.tracks.len(), 1);
        assert_eq!(recovered.tracks[0].id, prepared.track.id);
        assert_eq!(
            crate::local_media_store::load_publication(
                directory.path(),
                &prepared.plan.publication_id
            )
            .unwrap()
            .unwrap()
            .commit_receipt,
            Some(receipt)
        );
    }

    #[test]
    fn conflicting_partial_genesis_row_stays_hidden_and_requires_reconciliation() {
        let directory = tempdir().unwrap();
        let prepared = prepared_fixture(directory.path());
        let database = open_database(directory.path()).unwrap();
        let database = database.lock().unwrap();
        let mut values =
            track_values_with_publication(directory.path(), &prepared.track, &prepared.publication)
                .unwrap();
        values["title"] = Value::String("conflicting title".into());
        apply(
            &database,
            vec![mutation(
                "tracks",
                RelationalMutationKind::Upsert,
                values,
                None,
            )],
        )
        .unwrap();

        assert!(read_catalog_from(&database, directory.path())
            .unwrap()
            .tracks
            .is_empty());
        let error = reconcile_publications_locked(&database, directory.path()).unwrap_err();
        assert!(error.contains("RECONCILIATION_REQUIRED"));
        assert!(crate::local_media_store::load_publication(
            directory.path(),
            &prepared.plan.publication_id
        )
        .unwrap()
        .unwrap()
        .commit_receipt
        .is_none());
    }

    #[test]
    fn committed_rows_keep_visibility_after_favorite_and_listen_updates() {
        let directory = tempdir().unwrap();
        let prepared = prepared_fixture(directory.path());
        let track = publish_prepared(directory.path(), &prepared).unwrap();
        assert_eq!(track.id, prepared.track.id);
        set_favorite(directory.path(), &track.id, true).unwrap();
        record_listen(directory.path(), &track.id).unwrap();
        let library = read_catalog(directory.path()).unwrap();
        assert_eq!(library.tracks.len(), 1);
        assert!(library.tracks[0].favorite);
        assert_eq!(library.tracks[0].play_count, 1);
    }
}

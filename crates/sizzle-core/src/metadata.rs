use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;


#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectTag {
    pub name: String,
    pub score: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectTagOverride {
    pub tags: Vec<ProjectTag>,
    #[serde(rename = "primaryTag")]
    pub primary_tag: Option<String>,
}

pub type ProjectMarker = Option<String>;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectMeta {
    pub last_launched: Option<i64>,
    pub tag_override: Option<ProjectTagOverride>,
    pub marker: ProjectMarker,
    pub last_provider: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentPreset {
    pub label: String,
    pub command: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanSettings {
    pub scan_roots: Vec<String>,
    pub ignore_roots: Vec<String>,
    pub manual_project_roots: Vec<String>,
}

/// Preferred width in pixels of a side panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct PanelWidth(i32);

impl PanelWidth {
    const MAX: i32 = 4000;

    /// Clamped to `0..=4000`.
    pub fn new(pixels: i32) -> Self {
        Self(pixels.clamp(0, Self::MAX))
    }

    pub fn get(self) -> i32 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PanelWidths {
    /// The project list, shared by the whole window.
    pub projects: PanelWidth,
    /// The git panel, shared by all projects.
    pub git: PanelWidth,
}

impl Default for PanelWidths {
    fn default() -> Self {
        Self {
            projects: PanelWidth::new(240),
            git: PanelWidth::new(300),
        }
    }
}

/// Never fails: a bad width must not get the whole database treated as corrupt.
fn lenient_panel_widths<'de, D: serde::Deserializer<'de>>(d: D) -> Result<PanelWidths, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    let defaults = PanelWidths::default();
    let width = |key: &str, default: PanelWidth| match value.get(key) {
        None => default,
        Some(raw) => match raw.as_u64() {
            Some(pixels) => PanelWidth::new(i32::try_from(pixels).unwrap_or(i32::MAX)),
            None => {
                log::warn!("[sizzle] Ignoring invalid panelWidths.{key} in db.json: {raw}");
                default
            }
        },
    };
    Ok(PanelWidths {
        projects: width("projects", defaults.projects),
        git: width("git", defaults.git),
    })
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DB {
    projects: HashMap<String, ProjectMeta>,
    #[serde(default)]
    scan_settings: Option<ScanSettings>,
    #[serde(default)]
    agent_presets: Vec<AgentPreset>,
    #[serde(default)]
    kanban_board: Option<crate::kanban::KanbanBoard>,
    #[serde(default, deserialize_with = "lenient_panel_widths")]
    panel_widths: PanelWidths,
}

pub struct MetadataStore {
    config_dir: PathBuf,
    db_path: PathBuf,
    tmp_path: PathBuf,
    cache: Mutex<Option<DB>>,
}

impl MetadataStore {
    pub fn new(config_dir: PathBuf) -> Self {
        let db_path = config_dir.join("db.json");
        let tmp_path = config_dir.join("db.json.tmp");
        log::info!("[sizzle] MetadataStore db_path: {:?}", db_path);
        Self {
            config_dir,
            db_path,
            tmp_path,
            cache: Mutex::new(None),
        }
    }

    fn ensure_dir(&self) {
        fs::create_dir_all(&self.config_dir).ok();
    }

    fn read_db(&self) -> DB {
        let mut cache = self.cache.lock().unwrap();
        if let Some(ref db) = *cache {
            return db.clone();
        }
        self.ensure_dir();
        let db = match fs::read_to_string(&self.db_path) {
            Ok(raw) => serde_json::from_str(&raw).unwrap_or_else(|e| {
                let preview: String = raw.chars().take(500).collect();
                log::error!("[sizzle] Failed to parse db.json: {}. First 500 chars: {}", e, preview);
                self.quarantine_corrupt_db();
                DB::default()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                log::error!("[sizzle] db.json is not valid UTF-8: {}", e);
                self.quarantine_corrupt_db();
                DB::default()
            },
            Err(e) => {
                log::info!("[sizzle] Failed to read db.json: {}", e);
                DB::default()
            },
        };
        log::info!("[sizzle] read_db: {} projects, scan_settings: {}",
            db.projects.len(),
            if db.scan_settings.is_some() { "present" } else { "none" }
        );
        *cache = Some(db.clone());
        db
    }

    /// Move a corrupt (non-UTF-8 or unparseable) db.json aside so the empty database we fall back to
    /// can't silently overwrite it on the next write. Without this, a single
    /// hand-editing typo would wipe every project, preset and kanban card.
    fn quarantine_corrupt_db(&self) {
        let backup = self.config_dir.join(format!(
            "db.json.corrupt-{}",
            chrono::Utc::now().timestamp_millis()
        ));
        match fs::rename(&self.db_path, &backup) {
            Ok(()) => log::error!("[sizzle] Moved corrupt db.json to {:?}", backup),
            Err(e) => log::error!("[sizzle] Failed to back up corrupt db.json: {}", e),
        }
    }

    /// Atomically replace the on-disk database and only then update the cache.
    ///
    /// Keeping these operations ordered is important: a failed write must not
    /// make the process believe data was saved when the previous database is
    /// still the one on disk.
    fn write_db(&self, db: &DB) -> Result<(), String> {
        fs::create_dir_all(&self.config_dir)
            .map_err(|error| format!("Failed to create metadata directory: {error}"))?;
        let json = serde_json::to_string_pretty(db)
            .map_err(|error| format!("Failed to serialize metadata: {error}"))?;
        fs::write(&self.tmp_path, json)
            .map_err(|error| format!("Failed to write temporary metadata: {error}"))?;
        fs::rename(&self.tmp_path, &self.db_path)
            .map_err(|error| format!("Failed to replace metadata database: {error}"))?;
        let mut cache = self.cache.lock().unwrap();
        *cache = Some(db.clone());
        Ok(())
    }

    fn persist_db(&self, db: &DB) {
        if let Err(error) = self.write_db(db) {
            log::error!("[sizzle] {error}");
        }
    }

    fn normalize_root_path(root: &str) -> String {
        Path::new(root.trim()).canonicalize().unwrap_or_else(|_| PathBuf::from(root.trim()))
            .to_string_lossy()
            .to_string()
    }

    fn sanitize_root_list(values: &[String]) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        let mut result = Vec::new();
        for v in values {
            let trimmed = v.trim().to_string();
            if trimmed.is_empty() { continue; }
            let normalized = Self::normalize_root_path(&trimmed);
            if normalized.is_empty() { continue; }
            if seen.insert(normalized.clone()) {
                result.push(normalized);
            }
        }
        result
    }

    fn normalize_marker(marker: &ProjectMarker) -> ProjectMarker {
        match marker.as_deref() {
            Some("favorite") | Some("ignored") => marker.clone(),
            _ => None,
        }
    }

    fn normalize_tag_name(name: &str) -> String {
        name.trim().split_whitespace().collect::<Vec<_>>().join(" ")
    }

    fn normalize_tag_override(override_val: &ProjectTagOverride) -> ProjectTagOverride {
        let mut tag_map: HashMap<String, f64> = HashMap::new();
        for tag in &override_val.tags {
            let name = Self::normalize_tag_name(&tag.name);
            if name.is_empty() { continue; }
            let score = if tag.score.is_finite() && tag.score > 0.0 { tag.score } else { 0.0 };
            let entry = tag_map.entry(name).or_insert(0.0);
            *entry = entry.max(score);
        }

        let mut tags: Vec<ProjectTag> = tag_map
            .into_iter()
            .map(|(name, score)| ProjectTag { name, score })
            .collect();

        tags.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal)
            .then(a.name.cmp(&b.name)));

        let total_score: f64 = tags.iter().map(|t| t.score).sum();
        if total_score > 0.0 {
            for tag in &mut tags {
                tag.score /= total_score;
            }
        } else if !tags.is_empty() {
            let equal = 1.0 / tags.len() as f64;
            for tag in &mut tags {
                tag.score = equal;
            }
        }

        let primary_tag = override_val.primary_tag.as_ref()
            .map(|t| Self::normalize_tag_name(t))
            .filter(|t| !t.is_empty())
            .and_then(|t| {
                if tags.iter().any(|tag| tag.name == t) { Some(t) } else { None }
            })
            .or_else(|| tags.first().map(|t| t.name.clone()));

        ProjectTagOverride { tags, primary_tag }
    }

    pub fn get_metadata(&self, project_path: &str) -> ProjectMeta {
        let db = self.read_db();
        db.projects.get(project_path).cloned().unwrap_or_default()
    }

    pub fn set_last_launched(&self, project_path: &str) {
        let mut db = self.read_db();
        {
            let entry = db.projects.entry(project_path.to_string()).or_default();
            entry.last_launched = Some(chrono::Utc::now().timestamp_millis());
        }
        self.persist_db(&db);
    }

    /// Record an agent launch: update `last_launched` and `last_provider`
    /// together in a single read + write, so launching an agent doesn't pay for
    /// two separate full-db writes (one for each field).
    pub fn set_launch_metadata(&self, project_path: &str, provider: &str) {
        let mut db = self.read_db();
        {
            let entry = db.projects.entry(project_path.to_string()).or_default();
            entry.last_launched = Some(chrono::Utc::now().timestamp_millis());
            entry.last_provider = Some(provider.to_string());
        }
        self.persist_db(&db);
    }

    pub fn get_all_metadata(&self) -> HashMap<String, ProjectMeta> {
        let db = self.read_db();
        log::info!("[sizzle] get_all_metadata: {} entries in db", db.projects.len());
        let mut changed = false;
        let mut result = db.projects.clone();

        let before = result.len();
        result.retain(|path, _| Path::new(path).exists());
        let retained = result.len();
        if retained != before {
            log::info!("[sizzle]   removed {} non-existent paths", before - retained);
            changed = true;
        }

        for meta in result.values_mut() {
            if meta.tag_override.is_none() {
                // ensure it's None, not a weird value
            }
            let normalized = Self::normalize_marker(&meta.marker);
            if meta.marker != normalized {
                meta.marker = normalized;
                changed = true;
            }
        }

        if changed {
            let mut db = self.read_db();
            db.projects = result.clone();
            self.persist_db(&db);
        }

        result
    }

    #[allow(dead_code)]
    fn trim_missing(&self, db: &mut DB) -> bool {
        let before = db.projects.len();
        db.projects.retain(|path, _| Path::new(path).exists());
        db.projects.len() != before
    }

    pub fn set_tag_override(&self, project_path: &str, override_val: Option<ProjectTagOverride>) -> ProjectMeta {
        let mut db = self.read_db();
        let result = {
            let entry = db.projects.entry(project_path.to_string()).or_default();
            entry.tag_override = override_val.map(|o| Self::normalize_tag_override(&o));
            entry.marker = Self::normalize_marker(&entry.marker);
            entry.clone()
        };
        self.persist_db(&db);
        result
    }

    pub fn set_project_marker(&self, project_path: &str, marker: ProjectMarker) -> ProjectMeta {
        let mut db = self.read_db();
        let result = {
            let entry = db.projects.entry(project_path.to_string()).or_default();
            entry.marker = Self::normalize_marker(&marker);
            entry.clone()
        };
        self.persist_db(&db);
        result
    }

    pub fn rename_project_metadata(&self, old_path: &str, new_path: &str) {
        let mut db = self.read_db();
        if let Some(meta) = db.projects.remove(old_path) {
            db.projects.insert(new_path.to_string(), meta);
            self.persist_db(&db);
        }
    }

    pub fn get_scan_settings(&self) -> ScanSettings {
        let db = self.read_db();
        let settings = db.scan_settings.clone().unwrap_or(ScanSettings {
            scan_roots: vec![],
            ignore_roots: vec![],
            manual_project_roots: vec![],
        });

        log::info!("[sizzle] get_scan_settings: {} scan_roots, {} ignore_roots, {} manual_roots",
            settings.scan_roots.len(),
            settings.ignore_roots.len(),
            settings.manual_project_roots.len(),
        );
        if !settings.scan_roots.is_empty() {
            log::info!("[sizzle]   first scan_root: {:?}", settings.scan_roots[0]);
        }

        let normalized = ScanSettings {
            scan_roots: Self::sanitize_root_list(&settings.scan_roots),
            ignore_roots: Self::sanitize_root_list(&settings.ignore_roots),
            manual_project_roots: Self::sanitize_root_list(&settings.manual_project_roots),
        };

        // Write back if normalized differs
        if normalized != settings {
            let mut db = self.read_db();
            db.scan_settings = Some(normalized.clone());
            self.persist_db(&db);
        }

        normalized
    }

    pub fn set_scan_settings(&self, settings: &ScanSettings) -> ScanSettings {
        let normalized = ScanSettings {
            scan_roots: Self::sanitize_root_list(&settings.scan_roots),
            ignore_roots: Self::sanitize_root_list(&settings.ignore_roots),
            manual_project_roots: Self::sanitize_root_list(&settings.manual_project_roots),
        };
        let mut db = self.read_db();
        db.scan_settings = Some(normalized.clone());
        self.persist_db(&db);
        normalized
    }

    pub fn get_agent_presets(&self) -> Vec<AgentPreset> {
        self.read_db().agent_presets
    }

    pub fn set_agent_presets(&self, presets: Vec<AgentPreset>) -> Vec<AgentPreset> {
        let mut db = self.read_db();
        db.agent_presets = presets;
        self.persist_db(&db);
        db.agent_presets
    }

    pub fn get_panel_widths(&self) -> PanelWidths {
        self.read_db().panel_widths
    }

    pub fn set_panel_widths(&self, widths: PanelWidths) -> Result<(), String> {
        let mut db = self.read_db();
        db.panel_widths = widths;
        self.write_db(&db)
    }

    pub fn get_kanban_board(&self) -> crate::kanban::KanbanBoard {
        let db = self.read_db();
        db.kanban_board.clone().unwrap_or(crate::kanban::KanbanBoard::default_board())
    }

    pub fn set_kanban_board(&self, board: &crate::kanban::KanbanBoard) {
        let mut db = self.read_db();
        db.kanban_board = Some(board.clone());
        self.persist_db(&db);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dir() -> PathBuf {
        std::env::temp_dir().join(format!("sizzle-metadata-test-{}", uuid::Uuid::new_v4()))
    }

    fn db_with_project(path: &str) -> DB {
        DB {
            projects: HashMap::from([(path.to_string(), ProjectMeta::default())]),
            ..DB::default()
        }
    }

    fn widths_loaded_from(json: &str) -> PanelWidths {
        let config_dir = test_dir();
        fs::create_dir_all(&config_dir).unwrap();
        let store = MetadataStore::new(config_dir.clone());
        fs::write(&store.db_path, json).unwrap();
        let widths = store.get_panel_widths();
        fs::remove_dir_all(config_dir).unwrap();
        widths
    }

    #[test]
    fn db_without_panel_widths_loads_the_defaults() {
        assert_eq!(widths_loaded_from(r#"{"projects": {}}"#), PanelWidths::default());
    }

    #[test]
    fn absurd_panel_widths_are_replaced_without_losing_the_rest() {
        let widths = widths_loaded_from(
            r#"{"projects": {}, "panelWidths": {"projects": -5, "git": 99999999999}}"#,
        );
        assert_eq!(widths.projects, PanelWidths::default().projects);
        assert_eq!(widths.git, PanelWidth::new(i32::MAX));
        assert_eq!(
            widths_loaded_from(r#"{"projects": {}, "panelWidths": "wide"}"#),
            PanelWidths::default()
        );
    }

    #[test]
    fn saved_panel_widths_are_read_back() {
        let config_dir = test_dir();
        let widths = PanelWidths { projects: PanelWidth::new(180), git: PanelWidth::new(420) };
        MetadataStore::new(config_dir.clone()).set_panel_widths(widths).unwrap();

        assert_eq!(MetadataStore::new(config_dir.clone()).get_panel_widths(), widths);

        fs::remove_dir_all(config_dir).unwrap();
    }

    #[test]
    fn malformed_db_with_multibyte_char_at_the_preview_boundary_does_not_panic() {
        let config_dir = test_dir();
        fs::create_dir_all(&config_dir).unwrap();
        let store = MetadataStore::new(config_dir.clone());

        // Invalid JSON whose first 500 *bytes* end mid-way through a
        // multi-byte UTF-8 character, to exercise the truncated log preview.
        let mut raw = "x".repeat(499);
        raw.push('日');
        raw.push_str(&"y".repeat(50));
        fs::write(&store.db_path, raw).unwrap();

        let meta = store.get_metadata("anything");
        assert!(meta.last_launched.is_none());

        fs::remove_dir_all(config_dir).unwrap();
    }

    #[test]
    fn unparseable_db_is_preserved_when_new_metadata_is_written() {
        let config_dir = test_dir();
        fs::create_dir_all(&config_dir).unwrap();
        let store = MetadataStore::new(config_dir.clone());
        let corrupt = r#"{"projects": {"/home/me/proj": {"marker": "favorite",}}}"#;
        fs::write(&store.db_path, corrupt).unwrap();

        store.set_project_marker("/other", Some("favorite".to_string()));

        let preserved = fs::read_dir(&config_dir)
            .unwrap()
            .filter_map(|e| fs::read_to_string(e.unwrap().path()).ok())
            .filter(|content| content == corrupt)
            .count();
        assert_eq!(preserved, 1);
        assert!(store.get_metadata("/other").marker.is_some());

        fs::remove_dir_all(config_dir).unwrap();
    }

    #[test]
    fn non_utf8_db_is_preserved_when_new_metadata_is_written() {
        let config_dir = test_dir();
        fs::create_dir_all(&config_dir).unwrap();
        let store = MetadataStore::new(config_dir.clone());
        let corrupt: &[u8] = b"{\"projects\": {\"/home/me/\xff\": {}}}";
        fs::write(&store.db_path, corrupt).unwrap();

        store.set_project_marker("/other", Some("favorite".to_string()));

        let preserved = fs::read_dir(&config_dir)
            .unwrap()
            .filter_map(|e| fs::read(e.unwrap().path()).ok())
            .filter(|content| content == corrupt)
            .count();
        assert_eq!(preserved, 1);

        fs::remove_dir_all(config_dir).unwrap();
    }

    #[test]
    fn failed_write_keeps_the_last_persisted_database_in_cache() {
        let config_dir = test_dir();
        let mut store = MetadataStore::new(config_dir.clone());
        store.write_db(&db_with_project("persisted")).unwrap();

        // A temporary path whose parent does not exist makes the write fail.
        store.tmp_path = config_dir.join("missing").join("db.json.tmp");
        assert!(store.write_db(&db_with_project("unsaved")).is_err());

        let cached = store.read_db();
        assert!(cached.projects.contains_key("persisted"));
        assert!(!cached.projects.contains_key("unsaved"));

        fs::remove_dir_all(config_dir).unwrap();
    }

    #[test]
    fn get_all_metadata_persists_removed_project_paths() {
        let config_dir = test_dir();
        let existing_dir = config_dir.join("existing-project");
        fs::create_dir_all(&existing_dir).unwrap();
        let missing_path = config_dir.join("missing-project");
        let store = MetadataStore::new(config_dir.clone());
        store.write_db(&DB {
            projects: HashMap::from([
                (existing_dir.to_string_lossy().to_string(), ProjectMeta::default()),
                (missing_path.to_string_lossy().to_string(), ProjectMeta::default()),
            ]),
            ..DB::default()
        }).unwrap();

        let metadata = store.get_all_metadata();

        assert!(metadata.contains_key(&existing_dir.to_string_lossy().to_string()));
        assert!(!metadata.contains_key(&missing_path.to_string_lossy().to_string()));
        let persisted: DB = serde_json::from_str(&fs::read_to_string(&store.db_path).unwrap()).unwrap();
        assert!(!persisted.projects.contains_key(&missing_path.to_string_lossy().to_string()));

        fs::remove_dir_all(config_dir).unwrap();
    }
}

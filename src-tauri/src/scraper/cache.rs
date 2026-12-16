use std::path::Path;

use chrono::{Duration, Utc};
use rusqlite::{params, Connection};
use tracing::info;

use super::types::FilamentSpecs;

/// SQLite-backed cache for filament specifications with TTL-based expiration.
/// All operations are synchronous (rusqlite is blocking).
/// Callers in async contexts should use `tokio::task::spawn_blocking`.
pub struct FilamentCache {
    conn: Connection,
}

impl FilamentCache {
    /// Open or create the cache database at the given path.
    /// Creates the `filament_cache` table and index if they don't exist.
    pub fn new(db_path: &Path) -> Result<Self, String> {
        let conn = Connection::open(db_path)
            .map_err(|e| format!("Failed to open cache database at {:?}: {}", db_path, e))?;

        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS filament_cache (
                query TEXT PRIMARY KEY,
                specs_json TEXT NOT NULL,
                source_url TEXT NOT NULL,
                cached_at TEXT NOT NULL,
                expires_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_filament_cache_expires ON filament_cache(expires_at);",
        )
        .map_err(|e| format!("Failed to create cache table: {}", e))?;

        Ok(Self { conn })
    }

    /// Look up cached specs for the given query.
    /// Returns None if not found or if the entry has expired.
    /// The query is normalized (lowercase, trimmed, collapsed whitespace).
    pub fn get(&self, query: &str) -> Result<Option<FilamentSpecs>, String> {
        let key = normalize_query(query);
        let now = Utc::now().to_rfc3339();

        let mut stmt = self
            .conn
            .prepare("SELECT specs_json FROM filament_cache WHERE query = ?1 AND expires_at > ?2")
            .map_err(|e| format!("Failed to prepare cache query: {}", e))?;

        let result = stmt.query_row(params![key, now], |row| {
            let json: String = row.get(0)?;
            Ok(json)
        });

        match result {
            Ok(json) => {
                let specs: FilamentSpecs = serde_json::from_str(&json)
                    .map_err(|e| format!("Failed to deserialize cached specs: {}", e))?;
                if !worth_keeping(&specs) {
                    return Ok(None);
                }
                info!("Cache hit for '{}'", query);
                Ok(Some(specs))
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(format!("Cache lookup failed: {}", e)),
        }
    }

    /// Store specs in the cache with the given TTL in days.
    /// Overwrites any existing entry for the same query, unless the new specs
    /// say too little to be worth keeping.
    pub fn put(&self, query: &str, specs: &FilamentSpecs, ttl_days: i64) -> Result<(), String> {
        if !worth_keeping(specs) {
            info!("Not caching low-confidence specs for '{}'", query);
            return Ok(());
        }
        let key = normalize_query(query);
        let now = Utc::now();
        let expires = now + Duration::days(ttl_days);
        let json = serde_json::to_string(specs)
            .map_err(|e| format!("Failed to serialize specs for cache: {}", e))?;

        self.conn
            .execute(
                "INSERT OR REPLACE INTO filament_cache
                 (query, specs_json, source_url, cached_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    key,
                    json,
                    specs.source_url,
                    now.to_rfc3339(),
                    expires.to_rfc3339(),
                ],
            )
            .map_err(|e| format!("Failed to store specs in cache: {}", e))?;

        info!(
            "Cached specs for '{}' (expires in {} days)",
            query, ttl_days
        );
        Ok(())
    }

    /// What to answer when the user asks the AI about `name`: a good page
    /// result or, failing that, what the AI said before. A weak page result is
    /// what the user wants to get past.
    pub fn get_for_ai(&self, name: &str) -> Result<Option<FilamentSpecs>, String> {
        let by_name = self
            .get(name)?
            .filter(|s| s.source_url == "ai-knowledge" || s.extraction_confidence >= 0.7);
        match by_name {
            Some(specs) => Ok(Some(specs)),
            None => self.get(&ai_key(name)),
        }
    }

    /// Keeps the AI's answer beside the page result for the same name. Their
    /// confidences can't be compared, so neither may replace the other.
    pub fn put_ai_answer(
        &self,
        name: &str,
        specs: &FilamentSpecs,
        ttl_days: i64,
    ) -> Result<(), String> {
        self.put(&ai_key(name), specs, ttl_days)
    }

    /// Delete all expired entries from the cache.
    /// Returns the number of deleted rows.
    pub fn clear_expired(&self) -> Result<usize, String> {
        let now = Utc::now().to_rfc3339();
        let count = self
            .conn
            .execute(
                "DELETE FROM filament_cache WHERE expires_at < ?1",
                params![now],
            )
            .map_err(|e| format!("Failed to clear expired cache entries: {}", e))?;

        info!("Cleared {} expired cache entries", count);
        Ok(count)
    }
}

/// Below this confidence a result is a failed lookup rather than an answer.
/// Keeping it would hide the filament from every later search for a month.
///
/// Two scales meet here. The AI is told to answer 0.0 when it found nothing
/// and at least 0.3 otherwise; `html_extractor` adds up what it found, and a
/// nozzle temperature alone is 0.15.
const MIN_CACHED_CONFIDENCE: f32 = 0.1;

fn worth_keeping(specs: &FilamentSpecs) -> bool {
    specs.extraction_confidence >= MIN_CACHED_CONFIDENCE
}

/// Normalize a query key: lowercase, trim whitespace, collapse multiple spaces.
fn normalize_query(query: &str) -> String {
    query
        .trim()
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<&str>>()
        .join(" ")
}

/// The cache entry for the AI's own answer about `name`.
fn ai_key(name: &str) -> String {
    format!("ai-knowledge: {name}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn make_test_specs(serial: &str) -> FilamentSpecs {
        FilamentSpecs {
            serial: serial.to_string(),
            brand: "TestBrand".to_string(),
            material: "PLA".to_string(),
            nozzle_temp_min: Some(190),
            nozzle_temp_max: Some(220),
            bed_temp_min: Some(25),
            bed_temp_max: Some(60),
            nozzle_temperature: Some(210),
            nozzle_temperature_initial_layer: Some(215),
            hot_plate_temp: Some(55),
            hot_plate_temp_initial_layer: Some(55),
            cool_plate_temp: Some(50),
            cool_plate_temp_initial_layer: Some(50),
            eng_plate_temp: Some(55),
            eng_plate_temp_initial_layer: Some(55),
            textured_plate_temp: Some(55),
            textured_plate_temp_initial_layer: Some(55),
            max_volumetric_speed: Some(21.0),
            filament_flow_ratio: Some(0.98),
            pressure_advance: Some(0.04),
            fan_min_speed: Some(100),
            fan_max_speed: Some(100),
            overhang_fan_speed: Some(100),
            close_fan_the_first_x_layers: Some(1),
            additional_cooling_fan_speed: Some(80),
            fan_speed_percent: Some(100),
            slow_down_layer_time: Some(8),
            slow_down_min_speed: Some(20),
            retraction_distance_mm: Some(0.8),
            retraction_speed_mm_s: Some(30),
            deretraction_speed_mm_s: None,
            bridge_speed: Some(25),
            density_g_cm3: Some(1.24),
            diameter_mm: Some(1.75),
            temperature_vitrification: Some(55),
            filament_cost: Some(24.99),
            max_speed_mm_s: Some(200),
            source_url: "https://example.com/test".to_string(),
            extraction_confidence: 0.85,
        }
    }

    #[test]
    fn test_cache_put_and_get() {
        let dir = TempDir::new().unwrap();
        let cache = FilamentCache::new(&dir.path().join("test.db")).unwrap();
        let specs = make_test_specs("Test PLA");

        cache.put("Test PLA", &specs, 30).unwrap();
        let result = cache.get("Test PLA").unwrap();
        assert!(result.is_some());
        let cached = result.unwrap();
        assert_eq!(cached.serial, "Test PLA");
        assert_eq!(cached.brand, "TestBrand");
        assert_eq!(cached.nozzle_temp_min, Some(190));
        assert_eq!(cached.extraction_confidence, 0.85);
    }

    #[test]
    fn test_cache_get_nonexistent() {
        let dir = TempDir::new().unwrap();
        let cache = FilamentCache::new(&dir.path().join("test.db")).unwrap();

        let result = cache.get("nonexistent").unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_cache_expired_entry_returns_none() {
        let dir = TempDir::new().unwrap();
        let cache = FilamentCache::new(&dir.path().join("test.db")).unwrap();
        let specs = make_test_specs("Expired PLA");

        // Insert with TTL of 0 days (already expired)
        // We need to manually insert with an expired timestamp
        let key = normalize_query("Expired PLA");
        let now = Utc::now();
        let expired = now - Duration::hours(1);
        let json = serde_json::to_string(&specs).unwrap();

        cache
            .conn
            .execute(
                "INSERT OR REPLACE INTO filament_cache
                 (query, specs_json, source_url, cached_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    key,
                    json,
                    specs.source_url,
                    now.to_rfc3339(),
                    expired.to_rfc3339(),
                ],
            )
            .unwrap();

        let result = cache.get("Expired PLA").unwrap();
        assert!(result.is_none(), "Expired entry should return None");
    }

    #[test]
    fn test_cache_normalized_key() {
        let dir = TempDir::new().unwrap();
        let cache = FilamentCache::new(&dir.path().join("test.db")).unwrap();
        let specs = make_test_specs("Polymaker PLA Pro");

        cache.put("  Polymaker  PLA  Pro  ", &specs, 30).unwrap();

        // Should find with different spacing/casing
        let result = cache.get("polymaker pla pro").unwrap();
        assert!(result.is_some());

        let result = cache.get("POLYMAKER PLA PRO").unwrap();
        assert!(result.is_some());
    }

    #[test]
    fn test_cache_clear_expired() {
        let dir = TempDir::new().unwrap();
        let cache = FilamentCache::new(&dir.path().join("test.db")).unwrap();
        let specs = make_test_specs("Test PLA");

        // Insert one valid and one expired entry
        cache.put("valid entry", &specs, 30).unwrap();

        let key = normalize_query("expired entry");
        let now = Utc::now();
        let expired = now - Duration::hours(1);
        let json = serde_json::to_string(&specs).unwrap();

        cache
            .conn
            .execute(
                "INSERT OR REPLACE INTO filament_cache
                 (query, specs_json, source_url, cached_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    key,
                    json,
                    specs.source_url,
                    now.to_rfc3339(),
                    expired.to_rfc3339(),
                ],
            )
            .unwrap();

        let deleted = cache.clear_expired().unwrap();
        assert_eq!(deleted, 1);

        // Valid entry should still be there
        assert!(cache.get("valid entry").unwrap().is_some());
        // Expired entry should be gone
        assert!(cache.get("expired entry").unwrap().is_none());
    }

    #[test]
    fn test_cache_put_overwrites() {
        let dir = TempDir::new().unwrap();
        let cache = FilamentCache::new(&dir.path().join("test.db")).unwrap();

        let specs1 = make_test_specs("PLA v1");
        let mut specs2 = make_test_specs("PLA v2");
        specs2.nozzle_temp_min = Some(195);

        cache.put("test pla", &specs1, 30).unwrap();
        cache.put("test pla", &specs2, 30).unwrap();

        let result = cache.get("test pla").unwrap().unwrap();
        assert_eq!(result.serial, "PLA v2");
        assert_eq!(result.nozzle_temp_min, Some(195));
    }

    #[test]
    fn a_failed_lookup_is_neither_stored_nor_returned() {
        let dir = TempDir::new().unwrap();
        let cache = FilamentCache::new(&dir.path().join("cache.db")).unwrap();
        let mut empty = make_test_specs("Empty");
        empty.extraction_confidence = 0.0;

        // Read from a page without AI, which scores low even when it worked.
        let page = "<p>Nozzle Temperature: 200-230\u{b0}C, Bed: 55-65\u{b0}C</p>";
        let read = crate::scraper::html_extractor::extract(page, "Page PLA");
        cache.put("Page PLA", &read, 30).unwrap();
        let kept = cache
            .get("Page PLA")
            .unwrap()
            .expect("a real answer is kept");
        assert_eq!(kept.nozzle_temp_min, Some(200));
        let nothing = crate::scraper::html_extractor::extract("<p>Sold out</p>", "Gone PLA");
        cache.put("Gone PLA", &nothing, 30).unwrap();
        assert!(cache.get("Gone PLA").unwrap().is_none());

        cache.put("PLA", &make_test_specs("Good"), 30).unwrap();
        cache.put("pla", &empty, 30).unwrap();
        assert_eq!(cache.get("PLA").unwrap().unwrap().serial, "Good");

        // A row an earlier version stored is ignored too.
        cache
            .conn
            .execute(
                "UPDATE filament_cache SET specs_json = ?1",
                params![serde_json::to_string(&empty).unwrap()],
            )
            .unwrap();
        assert!(cache.get("PLA").unwrap().is_none());
    }

    #[test]
    fn test_normalize_query() {
        assert_eq!(normalize_query("  Hello  World  "), "hello world");
        assert_eq!(normalize_query("UPPER"), "upper");
        assert_eq!(normalize_query("  spaces  "), "spaces");
        assert_eq!(normalize_query("Polymaker  PLA   Pro"), "polymaker pla pro");
    }

    #[test]
    fn a_page_result_and_the_ais_answer_are_both_kept() {
        let dir = TempDir::new().unwrap();
        let cache = FilamentCache::new(&dir.path().join("cache.db")).unwrap();
        let answer = |name: &str, confidence: f32| {
            let mut specs = make_test_specs(name);
            specs.extraction_confidence = confidence;
            specs
        };
        let asked = || cache.get_for_ai("PLA").unwrap().map(|s| s.serial);
        cache.put("PLA", &answer("Page", 0.5), 30).unwrap();
        assert_eq!(asked(), None, "a weak page result");
        cache
            .put_ai_answer("pla", &answer("Guess", 0.6), 30)
            .unwrap();
        assert_eq!(cache.get("PLA").unwrap().unwrap().serial, "Page");
        assert_eq!(asked().as_deref(), Some("Guess"));
        cache.put("PLA", &answer("Good page", 0.7), 30).unwrap();
        assert_eq!(asked().as_deref(), Some("Good page"));
    }
}

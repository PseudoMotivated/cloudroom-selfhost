use super::{SpacetimeStore, StoreError};
use serde_json::{Map, Value};

impl SpacetimeStore {
    pub async fn get_settings(&self) -> Result<Map<String, Value>, StoreError> {
        let Some(raw) = self.get_config("settings").await? else {
            return Ok(Map::new());
        };
        Ok(serde_json::from_str(&raw)?)
    }

    pub async fn patch_settings(
        &self,
        patch: Map<String, Value>,
    ) -> Result<Map<String, Value>, StoreError> {
        let mut current = self.get_settings().await?;
        for (k, v) in patch {
            current.insert(k, v);
        }
        let encoded = serde_json::to_string(&Value::Object(current.clone()))?;
        self.set_config("settings", &encoded).await?;
        Ok(current)
    }
}

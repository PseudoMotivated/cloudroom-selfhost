use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const TOKEN_TTL: Duration = Duration::from_secs(12 * 60 * 60);

struct CachedProof {
    token: String,
    acquired_at: Instant,
}

pub(crate) struct CallerProofClient {
    gui_url: String,
    proof_dir: PathBuf,
    http: reqwest::Client,
    cache: Mutex<Option<CachedProof>>,
}

impl CallerProofClient {
    pub(crate) fn new(gui_url: String, gui_data_dir: &Path, http: reqwest::Client) -> Self {
        Self {
            gui_url,
            proof_dir: gui_data_dir.join("caller-proofs"),
            http,
            cache: Mutex::new(None),
        }
    }

    pub(crate) async fn invalidate(&self, token: &str) {
        let mut guard = self.cache.lock().await;
        if guard.as_ref().is_some_and(|cached| cached.token == token) {
            *guard = None;
        }
    }

    pub(crate) async fn acquire(&self, force_refresh: bool) -> Result<String, String> {
        let mut guard = self.cache.lock().await;
        if !force_refresh
            && let Some(cached) = guard.as_ref()
            && cached.acquired_at.elapsed() < TOKEN_TTL
        {
            return Ok(cached.token.clone());
        }

        let start_url = format!("{}/api/v1/caller-proofs", self.gui_url);
        let start_res = self
            .http
            .post(&start_url)
            .json(&serde_json::json!({}))
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .map_err(|err| format!("caller-proof start failed: {err}"))?;
        if !start_res.status().is_success() {
            return Err(format!(
                "caller-proof start failed: HTTP {}",
                start_res.status()
            ));
        }
        let started: serde_json::Value = start_res
            .json()
            .await
            .map_err(|err| format!("caller-proof start invalid JSON: {err}"))?;
        let id = started
            .get("id")
            .and_then(serde_json::Value::as_str)
            .filter(|value| is_valid_proof_id(value))
            .ok_or_else(|| "caller-proof start returned invalid id".to_owned())?;
        let directory = started
            .get("directory")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| "caller-proof start returned invalid directory".to_owned())?;
        let claim = started
            .get("claim")
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "caller-proof start returned invalid claim".to_owned())?;

        let dir_path = Path::new(directory);
        if !dir_path.is_absolute()
            || fs::canonicalize(dir_path).map_err(|e| format!("proof dir canonicalize: {e}"))?
                != fs::canonicalize(&self.proof_dir)
                    .map_err(|e| format!("expected proof dir canonicalize: {e}"))?
        {
            return Err("caller-proof directory does not match configured gui data dir".to_owned());
        }

        let proof_file = self.proof_dir.join(id);
        let write_result = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&proof_file)
            .and_then(|mut file| file.write_all(id.as_bytes()));
        if let Err(err) = write_result {
            let _ = fs::remove_file(&proof_file);
            return Err(format!("writing caller-proof file failed: {err}"));
        }

        let finish_url = format!("{}/api/v1/caller-proofs/{id}", self.gui_url);
        let finish = self
            .http
            .post(&finish_url)
            .json(&serde_json::json!({ "claim": claim }))
            .timeout(Duration::from_secs(5))
            .send()
            .await;
        let _ = fs::remove_file(&proof_file);

        let finish_res = finish.map_err(|err| format!("caller-proof finish failed: {err}"))?;
        if !finish_res.status().is_success() {
            return Err(format!(
                "caller-proof finish failed: HTTP {}",
                finish_res.status()
            ));
        }
        let finished: serde_json::Value = finish_res
            .json()
            .await
            .map_err(|err| format!("caller-proof finish invalid JSON: {err}"))?;
        let token = finished
            .get("token")
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "caller-proof finish returned no token".to_owned())?
            .to_owned();

        *guard = Some(CachedProof {
            token: token.clone(),
            acquired_at: Instant::now(),
        });
        Ok(token)
    }
}

fn is_valid_proof_id(id: &str) -> bool {
    let Some((left, right)) = id.split_once('-') else {
        return false;
    };
    left.len() == 12
        && right.len() == 32
        && left
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && right
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

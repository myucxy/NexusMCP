use crate::config::TrashConfig;
use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Duration, Utc};
use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrashEntryMeta {
    pub trash_id: String,
    pub original_path: PathBuf,
    pub deleted_at: DateTime<Utc>,
    pub tool: String,
    pub sha256: Option<String>,
    pub size_bytes: u64,
    pub is_dir: bool,
    pub payload_name: String,
}

#[derive(Debug, Clone)]
pub struct TrashManager {
    config: TrashConfig,
}

impl TrashManager {
    pub fn new(config: TrashConfig) -> Self {
        Self { config }
    }

    pub fn is_enabled(&self) -> bool {
        self.config.enabled
    }

    pub fn trash_root_for(&self, allowed_root: &Path) -> PathBuf {
        if let Some(custom) = &self.config.custom_dir {
            custom.clone()
        } else {
            allowed_root.join(".mcp_trash")
        }
    }

    pub fn move_to_trash(
        &self,
        target: &Path,
        allowed_root: &Path,
        tool_name: &str,
    ) -> Result<TrashEntryMeta> {
        if !target.exists() {
            return Err(anyhow!("目标不存在: {}", target.display()));
        }

        let is_dir = target.is_dir();
        let size_bytes = compute_size(target)?;
        let sha256 = if !is_dir && size_bytes <= 16 * 1024 * 1024 {
            Some(hash_file_sha256(target)?)
        } else {
            None
        };

        let now = Utc::now();
        let date_str = now.format("%Y-%m-%d").to_string();
        let time_str = now.format("%H%M%S").to_string();
        let rand_hex: u32 = rand::thread_rng().gen();
        let entry_name = format!("{time_str}_{rand_hex:08x}");
        let trash_id = format!("{date_str}/{entry_name}");

        let trash_root = self.trash_root_for(allowed_root);
        let entry_dir = trash_root.join(&date_str).join(&entry_name);
        let payload_dir = entry_dir.join("payload");
        fs::create_dir_all(&payload_dir)?;

        let payload_name = target
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "item".to_string());
        let dest = payload_dir.join(&payload_name);

        if fs::rename(target, &dest).is_err() {
            copy_recursive(target, &dest)?;
            if is_dir {
                fs::remove_dir_all(target)?;
            } else {
                fs::remove_file(target)?;
            }
        }

        let meta = TrashEntryMeta {
            trash_id,
            original_path: target.to_path_buf(),
            deleted_at: now,
            tool: tool_name.to_string(),
            sha256,
            size_bytes,
            is_dir,
            payload_name,
        };
        let meta_json = serde_json::to_string_pretty(&meta)?;
        fs::write(entry_dir.join("meta.json"), meta_json)?;

        Ok(meta)
    }

    pub fn list_entries(&self, allowed_roots: &[PathBuf]) -> Result<Vec<(PathBuf, TrashEntryMeta)>> {
        let mut results = Vec::new();
        let mut visited_roots = Vec::new();
        for root in allowed_roots {
            let troot = self.trash_root_for(root);
            if visited_roots.contains(&troot) || !troot.exists() {
                continue;
            }
            visited_roots.push(troot.clone());

            for date_entry in fs::read_dir(&troot)?.flatten() {
                if !date_entry.path().is_dir() {
                    continue;
                }
                for item in fs::read_dir(date_entry.path())?.flatten() {
                    let meta_path = item.path().join("meta.json");
                    if let Ok(raw) = fs::read_to_string(&meta_path) {
                        if let Ok(meta) = serde_json::from_str::<TrashEntryMeta>(&raw) {
                            results.push((item.path(), meta));
                        }
                    }
                }
            }
        }
        results.sort_by_key(|a| std::cmp::Reverse(a.1.deleted_at));
        Ok(results)
    }

    pub fn restore(&self, trash_id: &str, allowed_roots: &[PathBuf]) -> Result<PathBuf> {
        self.restore_checked(trash_id, allowed_roots, |_| Ok(()))
    }

    /// 恢复指定回收站条目，并在真正写入原路径前通过 `validate_target` 执行安全校验（如 PathGuard）
    pub fn restore_checked<F>(
        &self,
        trash_id: &str,
        allowed_roots: &[PathBuf],
        validate_target: F,
    ) -> Result<PathBuf>
    where
        F: FnOnce(&Path) -> Result<()>,
    {
        let normalized = trash_id.replace('\\', "/");
        for (entry_dir, meta) in self.list_entries(allowed_roots)? {
            if meta.trash_id == normalized {
                validate_target(&meta.original_path)?;
                let src = entry_dir.join("payload").join(&meta.payload_name);
                if !src.exists() {
                    return Err(anyhow!("回收站负载已丢失: {}", src.display()));
                }
                if meta.original_path.exists() {
                    return Err(anyhow!(
                        "原路径已存在文件，请先移走再恢复: {}",
                        meta.original_path.display()
                    ));
                }
                if let Some(parent) = meta.original_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                if fs::rename(&src, &meta.original_path).is_err() {
                    copy_recursive(&src, &meta.original_path)?;
                }
                let _ = fs::remove_dir_all(&entry_dir);
                return Ok(meta.original_path);
            }
        }
        Err(anyhow!("未找到指定的 trash_id: {trash_id}"))
    }

    pub fn cleanup(&self, allowed_roots: &[PathBuf]) -> Result<usize> {
        let mut entries = self.list_entries(allowed_roots)?;
        entries.sort_by_key(|a| a.1.deleted_at);

        let cutoff = Utc::now() - Duration::days(self.config.retention_days as i64);
        let max_bytes = self.config.max_size_mb * 1024 * 1024;
        let mut total_bytes: u64 = entries.iter().map(|(_, m)| m.size_bytes).sum();
        let mut removed = 0usize;

        for (entry_dir, meta) in entries {
            let expired = meta.deleted_at < cutoff;
            let over_quota = total_bytes > max_bytes;
            if (expired || over_quota) && fs::remove_dir_all(&entry_dir).is_ok() {
                total_bytes = total_bytes.saturating_sub(meta.size_bytes);
                removed += 1;
            }
        }
        Ok(removed)
    }
}

pub fn hash_file_sha256(path: &Path) -> Result<String> {
    let data = fs::read(path).with_context(|| format!("读取文件计算哈希失败: {}", path.display()))?;
    Ok(hash_bytes_sha256(&data))
}

pub fn hash_bytes_sha256(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

fn compute_size(path: &Path) -> Result<u64> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Ok(0);
    }
    if meta.is_file() {
        return Ok(meta.len());
    }
    let mut total = 0u64;
    for entry in fs::read_dir(path)?.flatten() {
        total = total.saturating_add(compute_size(&entry.path())?);
    }
    Ok(total)
}

fn copy_recursive(src: &Path, dst: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        return Err(anyhow!(
            "拒绝递归复制符号链接（防止越界或循环）: {}",
            src.display()
        ));
    }
    if meta.is_file() {
        fs::copy(src, dst)?;
        return Ok(());
    }
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)?.flatten() {
        let from = entry.path();
        let to = dst.join(entry.file_name());
        copy_recursive(&from, &to)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_trash_move_and_restore() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let file = root.join("hello.txt");
        fs::write(&file, "world").unwrap();

        let mgr = TrashManager::new(TrashConfig::default());
        let meta = mgr.move_to_trash(&file, &root, "fs_delete").unwrap();
        assert!(!file.exists());

        let restored = mgr.restore(&meta.trash_id, &[root]).unwrap();
        assert_eq!(restored, file);
        assert_eq!(fs::read_to_string(&file).unwrap(), "world");
    }
}

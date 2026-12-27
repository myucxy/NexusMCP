use crate::config::SecurityConfig;
use anyhow::{anyhow, Context, Result};
use globset::{Glob, GlobBuilder, GlobSet, GlobSetBuilder};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessMode {
    Read,
    Write,
}

#[derive(Debug, Clone)]
pub struct PathGuard {
    allowed_roots: Vec<PathBuf>,
    read_only: bool,
    allow_exceptions: GlobSet,
    deny_read_write: GlobSet,
    deny_write_only: GlobSet,
}

const DEFAULT_DENY_READ_WRITE: &[&str] = &[
    "**/.env",
    "**/.env.*",
    "**/*.pem",
    "**/*.key",
    "**/*.p12",
    "**/*.pfx",
    "**/*.jks",
    "**/id_rsa",
    "**/id_rsa.*",
    "**/id_ed25519",
    "**/id_ed25519.*",
    "**/.ssh/**",
    "**/.aws/**",
    "**/.kube/**",
    "**/.gnupg/**",
    "**/*credentials*.json",
    "**/*service-account*.json",
    "**/secrets.toml",
    "**/nexus-mcp.toml",
    "**/omni-fs-mcp.toml",
    "**/.cloudflared",
    "**/.cloudflared/**",
    "**/oauth_tokens.json",
    "**/.mcp_trash",
    "**/.mcp_trash/**",
];

const DEFAULT_DENY_WRITE_ONLY: &[&str] = &[
    "**/.git",
    "**/.git/**",
    "**/node_modules/**",
    "**/target/**",
    "**/.venv/**",
];

impl PathGuard {
    pub fn new(
        roots: &[PathBuf],
        read_only: bool,
        security: &SecurityConfig,
    ) -> Result<Self> {
        let mut canonical_roots = Vec::with_capacity(roots.len());
        for root in roots {
            let c = dunce::canonicalize(root)
                .with_context(|| format!("allowed_root 不存在或无法访问: {}", root.display()))?;
            canonical_roots.push(c);
        }

        let allow_exceptions = build_globset(&security.allow_exceptions)?;

        let mut rw_patterns: Vec<String> = DEFAULT_DENY_READ_WRITE
            .iter()
            .map(|s| s.to_string())
            .collect();
        rw_patterns.extend(security.extra_deny_read_write.iter().cloned());
        let deny_read_write = build_globset(&rw_patterns)?;

        let mut w_patterns: Vec<String> = DEFAULT_DENY_WRITE_ONLY
            .iter()
            .map(|s| s.to_string())
            .collect();
        w_patterns.extend(security.extra_deny_write.iter().cloned());
        let deny_write_only = build_globset(&w_patterns)?;

        Ok(Self {
            allowed_roots: canonical_roots,
            read_only,
            allow_exceptions,
            deny_read_write,
            deny_write_only,
        })
    }

    pub fn allowed_roots(&self) -> &[PathBuf] {
        &self.allowed_roots
    }

    pub fn resolve(
        &self,
        raw_path: &str,
        base_dir: Option<&Path>,
        mode: AccessMode,
    ) -> Result<(PathBuf, PathBuf)> {
        if mode == AccessMode::Write && self.read_only {
            return Err(anyhow!("当前服务处于只读模式（read_only = true），拒绝写入"));
        }

        let input = Path::new(raw_path);
        let candidate = if input.is_absolute() {
            input.to_path_buf()
        } else if let Some(base) = base_dir {
            base.join(input)
        } else {
            self.allowed_roots[0].join(input)
        };

        let resolved = canonicalize_allowing_nonexistent(&candidate)?;

        let matched_root = self
            .allowed_roots
            .iter()
            .find(|root| path_starts_with_ci(&resolved, root))
            .cloned()
            .ok_or_else(|| {
                anyhow!("路径越界：{} 不在允许的白名单目录内", resolved.display())
            })?;

        self.check_deny_rules(&resolved, &matched_root, mode)?;
        Ok((resolved, matched_root))
    }

    pub fn is_read_denied(&self, abs_path: &Path, root: &Path) -> bool {
        self.check_deny_rules(abs_path, root, AccessMode::Read).is_err()
    }

    fn check_deny_rules(&self, abs_path: &Path, root: &Path, mode: AccessMode) -> Result<()> {
        let abs_norm = normalize_for_glob(abs_path);
        let rel_norm = abs_path
            .strip_prefix(root)
            .map(normalize_for_glob)
            .unwrap_or_else(|_| abs_norm.clone());

        if self.allow_exceptions.is_match(&abs_norm) || self.allow_exceptions.is_match(&rel_norm) {
            return Ok(());
        }

        if self.deny_read_write.is_match(&abs_norm) || self.deny_read_write.is_match(&rel_norm) {
            return Err(anyhow!("路径命中高敏黑名单（禁止读写）: {}", abs_path.display()));
        }

        if mode == AccessMode::Write
            && (self.deny_write_only.is_match(&abs_norm)
                || self.deny_write_only.is_match(&rel_norm))
        {
            return Err(anyhow!(
                "路径命中只读保护黑名单（禁止修改或删除）: {}",
                abs_path.display()
            ));
        }

        Ok(())
    }
}

fn build_globset(patterns: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pat in patterns {
        builder.add(compile_glob(pat)?);
    }
    Ok(builder.build()?)
}

fn compile_glob(pat: &str) -> Result<Glob> {
    GlobBuilder::new(pat)
        .case_insensitive(cfg!(windows))
        .literal_separator(false)
        .build()
        .with_context(|| format!("无效的黑名单 glob 规则: {pat}"))
}

/// 字符串能否编译为黑名单 glob（用于启动时自动加入的路径）
pub(crate) fn is_valid_glob(pat: &str) -> bool {
    compile_glob(pat).is_ok()
}

pub(crate) fn normalize_for_glob(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn path_starts_with_ci(path: &Path, root: &Path) -> bool {
    #[cfg(windows)]
    {
        let p = normalize_for_glob(path).to_lowercase();
        let r = normalize_for_glob(root).to_lowercase();
        let r_trimmed = r.trim_end_matches('/');
        p == r_trimmed || p.starts_with(&format!("{r_trimmed}/"))
    }
    #[cfg(not(windows))]
    {
        path.starts_with(root)
    }
}

/// 解析为规范的绝对路径；末尾不存在的部分按字面拼到最近存在的祖先上
pub(crate) fn canonicalize_allowing_nonexistent(path: &Path) -> Result<PathBuf> {
    if path.exists() {
        return dunce::canonicalize(path)
            .with_context(|| format!("无法解析路径: {}", path.display()));
    }

    let mut cur = path.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();

    while !cur.exists() {
        let name = cur
            .file_name()
            .ok_or_else(|| anyhow!("路径无有效已存在父目录: {}", path.display()))?
            .to_os_string();
        tail.push(name);
        if !cur.pop() {
            return Err(anyhow!("路径无有效已存在父目录: {}", path.display()));
        }
    }

    let mut base = dunce::canonicalize(&cur)
        .with_context(|| format!("无法解析父目录: {}", cur.display()))?;

    for part in tail.into_iter().rev() {
        let p = Path::new(&part);
        for comp in p.components() {
            match comp {
                Component::Normal(seg) => base.push(seg),
                _ => return Err(anyhow!("路径包含非法组件: {}", path.display())),
            }
        }
    }
    Ok(base)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_path_guard_rules() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        std::fs::write(root.join(".env"), "SECRET=1").unwrap();
        std::fs::write(root.join(".env.example"), "SECRET=demo").unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git").join("HEAD"), "ref: refs/heads/main").unwrap();

        let guard =
            PathGuard::new(std::slice::from_ref(&root), false, &SecurityConfig::default()).unwrap();

        assert!(guard.resolve(".env", None, AccessMode::Read).is_err());
        assert!(guard.resolve(".env", None, AccessMode::Write).is_err());
        assert!(guard.resolve(".env.example", None, AccessMode::Read).is_ok());
        assert!(guard.resolve(".git/HEAD", None, AccessMode::Read).is_ok());
        assert!(guard.resolve(".git/HEAD", None, AccessMode::Write).is_err());
        assert!(guard.resolve("../outside.txt", None, AccessMode::Read).is_err());
    }
}

//! ワークスペースの検証（設計 5.3）。
//!
//! クライアントが指定するのは、プロファイルの `workspace_roots` 配下の**相対パス**だけ。
//!
//! 1. 文字列の段階で、空・絶対パス・`..`・NUL を拒否する
//! 2. ルートと対象を `canonicalize`（シンボリックリンクを解決）してから、対象が**ルートの配下に
//!    あるか**を判定する。ルートの外を指すシンボリックリンクによる脱出は、ここで防ぐ
//! 3. ルート自身（`.`）は許さない。必ず配下のディレクトリ
//!
//! ルートが複数あるときは、設定の順に探し、最初に見つかったものを使う。
//!
//! クライアントへ返すエラーは、「ルートの外」と「存在しない」を区別しない（ルートの外に
//! 何があるかを漏らさないため。設計 8.7）。区別は、ログのために [`WorkspaceError`] に残す。
//!
//! # 判定してから使うまでの間（TOCTOU）
//!
//! ここで判定したパスは、起動までの間に差し替えられる（シンボリックリンクの付け替えなど）
//! 可能性がある。この関数だけでは防げない。エージェントのサンドボックスが、ワークスペースを
//! bind mount で固定して防ぐ（#12）。

use std::path::{Component, Path, PathBuf};

const MAX_LEN: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WorkspaceError {
    /// 形が不正（空、絶対パス、`..`、長すぎるなど）。
    #[error("invalid workspace path")]
    Invalid,
    /// どのルートの配下にも、そのディレクトリがない。
    #[error("workspace not found")]
    NotFound,
    /// 解決した結果が、ルートの外になる（シンボリックリンクによる脱出）。ログ用。
    #[error("workspace resolves outside of the allowed roots")]
    Outside,
}

impl WorkspaceError {
    /// クライアントに返すエラーコード。`NotFound` と `Outside` は同じにする。
    pub fn code(&self) -> &'static str {
        match self {
            Self::Invalid => "invalid_workspace",
            Self::NotFound | Self::Outside => "workspace_not_found",
        }
    }

    /// クライアントに返すメッセージ。内部のパスを含めない。
    pub fn client_message(&self) -> &'static str {
        match self {
            Self::Invalid => "workspace must be a relative path inside the allowed roots",
            Self::NotFound | Self::Outside => "workspace not found",
        }
    }
}

/// 検証済みのワークスペース。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedWorkspace {
    /// どのルートの配下にあったか（canonicalize 済み）。
    pub root: PathBuf,
    /// ワークスペースのパス（canonicalize 済みで、`root` の配下）。
    pub path: PathBuf,
}

/// 相対パスの形を検証し、`Normal` な要素だけを取り出す。
fn clean_relative(relative: &str) -> Result<PathBuf, WorkspaceError> {
    if relative.is_empty() || relative.len() > MAX_LEN || relative.contains('\0') {
        return Err(WorkspaceError::Invalid);
    }
    let mut clean = PathBuf::new();
    for component in Path::new(relative).components() {
        match component {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            // `..`、絶対パス（`/`）、Windows のプレフィックス
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(WorkspaceError::Invalid);
            }
        }
    }
    if clean.as_os_str().is_empty() {
        // `.` や `./` だけ。ルート自身は許さない
        return Err(WorkspaceError::Invalid);
    }
    Ok(clean)
}

/// `relative` を、`roots` のどれかの配下のディレクトリに解決する。
pub fn resolve(roots: &[PathBuf], relative: &str) -> Result<ResolvedWorkspace, WorkspaceError> {
    let clean = clean_relative(relative)?;

    let mut outside = false;
    for root in roots {
        // ルートが存在しない（設定の誤り）なら、そのルートは飛ばす
        let Ok(canonical_root) = std::fs::canonicalize(root) else {
            continue;
        };
        let Ok(canonical) = std::fs::canonicalize(canonical_root.join(&clean)) else {
            continue;
        };
        // `Path::starts_with` は要素ごとの比較なので、`/srv/src2` は `/srv/src` の配下にならない
        if canonical == canonical_root || !canonical.starts_with(&canonical_root) {
            outside = true;
            continue;
        }
        if !canonical.is_dir() {
            continue;
        }
        return Ok(ResolvedWorkspace {
            root: canonical_root,
            path: canonical,
        });
    }
    Err(if outside {
        WorkspaceError::Outside
    } else {
        WorkspaceError::NotFound
    })
}

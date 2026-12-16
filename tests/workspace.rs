use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use toboe::workspace::{WorkspaceError, resolve};

struct Tree {
    dir: tempfile::TempDir,
}

impl Tree {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        // <tmp>/src/{app,app/sub,notes.txt}、<tmp>/src2/app、<tmp>/secret/key
        for d in ["src/app/sub", "src2/app", "secret"] {
            fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        fs::write(dir.path().join("src/notes.txt"), "x").unwrap();
        fs::write(dir.path().join("secret/key"), "k").unwrap();
        Self { dir }
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn canon(&self, rel: &str) -> PathBuf {
        fs::canonicalize(self.p(rel)).unwrap()
    }

    fn roots(&self) -> Vec<PathBuf> {
        vec![self.p("src")]
    }
}

fn ok(roots: &[PathBuf], rel: &str) -> PathBuf {
    resolve(roots, rel)
        .unwrap_or_else(|e| panic!("{rel:?} should resolve: {e}"))
        .path
}

fn err(roots: &[PathBuf], rel: &str) -> WorkspaceError {
    match resolve(roots, rel) {
        Err(e) => e,
        Ok(w) => panic!("{rel:?} must be rejected, got {:?}", w.path),
    }
}

#[test]
fn resolves_directories_inside_the_root() {
    let t = Tree::new();
    assert_eq!(ok(&t.roots(), "app"), t.canon("src/app"));
    assert_eq!(ok(&t.roots(), "app/sub"), t.canon("src/app/sub"));
    // 余分な `.` や末尾の `/` は問題ない
    assert_eq!(ok(&t.roots(), "./app/./sub/"), t.canon("src/app/sub"));
    let w = resolve(&t.roots(), "app").unwrap();
    assert_eq!(w.root, t.canon("src"));
}

#[test]
fn rejects_malformed_paths() {
    let t = Tree::new();
    for bad in [
        "",
        ".",
        "./",
        "/",
        "/etc",
        "/src/app",
        "..",
        "../secret",
        "app/../../secret",
        "app/..",
        "a\0b",
    ] {
        assert_eq!(err(&t.roots(), bad), WorkspaceError::Invalid, "{bad:?}");
    }
    assert_eq!(err(&t.roots(), &"a/".repeat(2000)), WorkspaceError::Invalid);
}

#[test]
fn missing_paths_and_files_are_not_found() {
    let t = Tree::new();
    assert_eq!(err(&t.roots(), "nope"), WorkspaceError::NotFound);
    assert_eq!(err(&t.roots(), "app/nope"), WorkspaceError::NotFound);
    // ファイルはワークスペースにならない
    assert_eq!(err(&t.roots(), "notes.txt"), WorkspaceError::NotFound);
}

#[test]
fn a_symlink_to_outside_the_root_is_rejected() {
    let t = Tree::new();
    symlink(t.p("secret"), t.p("src/escape")).unwrap();
    assert_eq!(err(&t.roots(), "escape"), WorkspaceError::Outside);
    // 途中のディレクトリがシンボリックリンクでも、同じ
    symlink(t.p("secret"), t.p("src/app/via")).unwrap();
    assert_eq!(err(&t.roots(), "app/via"), WorkspaceError::Outside);
    // 相対パスのシンボリックリンクで、`..` を使って外に出る場合
    symlink("../../secret", t.p("src/app/rel")).unwrap();
    assert_eq!(err(&t.roots(), "app/rel"), WorkspaceError::Outside);
}

/// 名前の前方が同じディレクトリ（`src2`）を、`src` の配下と取り違えない。
#[test]
fn a_sibling_with_the_same_name_prefix_is_not_inside_the_root() {
    let t = Tree::new();
    symlink(t.p("src2/app"), t.p("src/sibling")).unwrap();
    assert_eq!(err(&t.roots(), "sibling"), WorkspaceError::Outside);
}

#[test]
fn a_symlink_that_stays_inside_the_root_is_allowed() {
    let t = Tree::new();
    symlink(t.p("src/app/sub"), t.p("src/alias")).unwrap();
    assert_eq!(ok(&t.roots(), "alias"), t.canon("src/app/sub"));
}

/// ルート自身をワークスペースにはできない（シンボリックリンクで戻る場合も）。
#[test]
fn the_root_itself_is_not_a_workspace() {
    let t = Tree::new();
    symlink(t.p("src"), t.p("src/self")).unwrap();
    assert_eq!(err(&t.roots(), "self"), WorkspaceError::Outside);
}

#[test]
fn a_root_that_is_itself_a_symlink_works() {
    let t = Tree::new();
    symlink(t.p("src"), t.p("link-to-src")).unwrap();
    let roots = vec![t.p("link-to-src")];
    assert_eq!(ok(&roots, "app"), t.canon("src/app"));
    // その中での脱出は、やはり拒否される
    symlink(t.p("secret"), t.p("src/escape")).unwrap();
    assert_eq!(err(&roots, "escape"), WorkspaceError::Outside);
}

#[test]
fn multiple_roots_are_searched_in_order() {
    let t = Tree::new();
    let roots = vec![t.p("src"), t.p("src2")];
    // `app` は両方にある。先のルートが勝つ
    assert_eq!(ok(&roots, "app"), t.canon("src/app"));
    // `sub` は先のルートにだけある（`app/sub`）。`app/sub` を src2 で探しても見つからないので、src が使われる
    assert_eq!(ok(&roots, "app/sub"), t.canon("src/app/sub"));
    fs::create_dir(t.p("src2/only-here")).unwrap();
    assert_eq!(ok(&roots, "only-here"), t.canon("src2/only-here"));
    // 先のルートでは脱出になるが、後のルートに正しいものがあれば、それを使う
    symlink(t.p("secret"), t.p("src/only-here")).unwrap();
    assert_eq!(ok(&roots, "only-here"), t.canon("src2/only-here"));
}

#[test]
fn a_missing_root_is_skipped() {
    let t = Tree::new();
    let roots = vec![t.p("does-not-exist"), t.p("src")];
    assert_eq!(ok(&roots, "app"), t.canon("src/app"));
    assert_eq!(
        err(&[t.p("does-not-exist")], "app"),
        WorkspaceError::NotFound
    );
    assert_eq!(err(&[], "app"), WorkspaceError::NotFound);
}

/// クライアントには、「ルートの外」と「存在しない」を区別して見せない。
#[test]
fn client_errors_do_not_reveal_whether_a_path_exists_outside_the_root() {
    let t = Tree::new();
    symlink(t.p("secret"), t.p("src/escape")).unwrap();
    let outside = err(&t.roots(), "escape");
    let missing = err(&t.roots(), "nope");
    assert_ne!(outside, missing, "the log can tell them apart");
    assert_eq!(outside.code(), missing.code());
    assert_eq!(outside.client_message(), missing.client_message());
    for e in [&outside, &missing, &WorkspaceError::Invalid] {
        let msg = e.client_message();
        assert!(!msg.contains('/') && !msg.contains("secret"), "{msg}");
    }
}

#[test]
fn unicode_and_spaces_in_names_work() {
    let t = Tree::new();
    fs::create_dir_all(t.p("src/日本語 の/プロジェクト")).unwrap();
    assert_eq!(
        ok(&t.roots(), "日本語 の/プロジェクト"),
        t.canon("src/日本語 の/プロジェクト")
    );
    let _ = Path::new("");
}

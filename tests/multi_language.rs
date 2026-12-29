//! Integration tests covering TypeScript/TSX/JavaScript, Python, Go, Kotlin, Swift, PHP,
//! polyglot language-family isolation, and strict vs `--lenient` parse error handling.

use codegraphen::{
    sync_repository, sync_repository_with_options, AnalyzerRegistry, CodeGraphDb, CodeGraphQuery,
    CodeGraphenError, SyncOptions,
};
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("codegraphen_ml_{tag}_{nanos}"));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn write(root: &Path, rel: &str, content: &str) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).expect("create parent");
    }
    fs::write(full, content).expect("write file");
}

#[test]
fn typescript_tsx_and_javascript_cross_file_graph() {
    let dir = temp_dir("ts");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "src/contracts.ts",
        r#"
export interface Store {
    save(id: string): void;
}
export class BaseStore {
    protected audit(msg: string): void {}
}
"#,
    );
    write(
        &repo,
        "src/service.ts",
        r#"
import { BaseStore, Store } from "./contracts";

export class UserStore extends BaseStore implements Store {
    save(id: string): void {
        this.audit(id);
    }
}

export const runUser = (store: UserStore) => {
    store.save("u1");
    formatName("alice");
};
"#,
    );
    write(
        &repo,
        "src/util.js",
        r#"
export function formatName(name) {
    return name.trim();
}
"#,
    );
    write(
        &repo,
        "src/App.tsx",
        r#"
import { runUser, UserStore } from "./service";

export function AppView() {
    const store = new UserStore();
    return runUser(store);
}
"#,
    );
    write(
        &repo,
        "src/service.test.ts",
        r#"
import { formatName } from "./util";
export function testFormat() {
    return formatName("bob");
}
"#,
    );

    let report = sync_repository(&repo, &db, &registry).expect("sync ts/tsx/js");
    assert_eq!(report.files_added, 5);
    assert_eq!(report.files_skipped, 0);

    let q = CodeGraphQuery::open(&db).expect("open query");

    // Cross-file path .tsx -> .ts -> .js works within js_ts language family.
    let path = q.path("AppView", "formatName", "calls", 8).expect("path");
    assert!(path.reachable, "expected AppView -> runUser -> formatName");
    assert_eq!(
        path.cell_ids,
        vec![
            "sym:src/App.tsx:function:AppView",
            "sym:src/service.ts:function:runUser",
            "sym:src/util.js:function:formatName",
        ]
    );

    // Typed parameter + `this.audit()` resolution.
    let save_path = q
        .path("runUser", "BaseStore::audit", "calls", 8)
        .expect("audit path");
    assert!(save_path.reachable);

    // Class extends / implements relations resolve to class / interface.
    let ctx = q
        .context("UserStore", false, false)
        .expect("UserStore context");
    assert!(ctx
        .outgoing
        .iter()
        .any(|e| e.relation_type == "extends" && e.peer_label == "BaseStore"));
    assert!(ctx
        .outgoing
        .iter()
        .any(|e| e.relation_type == "implements" && e.peer_label == "Store"));

    // *.test.ts callers are excluded by default and included when requested.
    let callers_prod = q
        .callers("formatName", "calls", 2, false)
        .expect("prod callers");
    assert!(callers_prod.iter().all(|n| n.label != "testFormat"));
    let callers_all = q
        .callers("formatName", "calls", 2, true)
        .expect("all callers");
    assert!(callers_all.iter().any(|n| n.label == "testFormat"));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn python_classes_self_calls_and_test_filtering() {
    let dir = temp_dir("py");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "pkg/base.py",
        r#"
class BaseRepo:
    def log_op(self, msg: str):
        pass
"#,
    );
    write(
        &repo,
        "pkg/repo.py",
        r#"
from pkg.base import BaseRepo

class UserRepo(BaseRepo):
    def fetch(self, uid: str):
        self.log_op(uid)

def run_job(repo: UserRepo):
    repo.fetch("1")
"#,
    );
    write(
        &repo,
        "tests/test_repo.py",
        r#"
from pkg.repo import run_job, UserRepo

def test_run_job():
    repo = UserRepo()
    run_job(repo)
"#,
    );

    let report = sync_repository(&repo, &db, &registry).expect("sync py");
    assert_eq!(report.files_added, 3);

    let q = CodeGraphQuery::open(&db).expect("open query");
    let path = q
        .path("run_job", "BaseRepo::log_op", "calls", 8)
        .expect("py path");
    assert!(path.reachable);

    let ctx = q
        .context("UserRepo", false, false)
        .expect("UserRepo context");
    assert!(ctx
        .outgoing
        .iter()
        .any(|e| e.relation_type == "extends" && e.peer_label == "BaseRepo"));

    let callers_prod = q.callers("run_job", "calls", 2, false).expect("prod");
    assert!(callers_prod.is_empty());
    let callers_all = q.callers("run_job", "calls", 2, true).expect("all");
    assert!(callers_all.iter().any(|n| n.label == "test_run_job"));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn go_structs_interfaces_receiver_methods_and_tests() {
    let dir = temp_dir("go");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "internal/store/store.go",
        r#"
package store

type Reader interface {
    Get(id string) string
}

type Store struct{}

func NewStore() *Store {
    return &Store{}
}

func (s *Store) validate(id string) bool {
    return id != ""
}

func (s *Store) Insert(id string) {
    s.validate(id)
}
"#,
    );
    write(
        &repo,
        "cmd/app/main.go",
        r#"
package main

import "example.com/internal/store"

func main() {
    s := store.NewStore()
    s.Insert("42")
}
"#,
    );
    write(
        &repo,
        "internal/store/store_test.go",
        r#"
package store

import "testing"

func TestInsert(t *testing.T) {
    s := NewStore()
    s.Insert("t1")
}
"#,
    );

    let report = sync_repository(&repo, &db, &registry).expect("sync go");
    assert_eq!(report.files_added, 3);

    let q = CodeGraphQuery::open(&db).expect("open query");
    let path = q
        .path("main", "Store::validate", "calls", 8)
        .expect("go path");
    assert!(
        path.reachable,
        "expected main -> Store::Insert -> Store::validate"
    );

    let callers_prod = q.callers("Store::Insert", "calls", 2, false).expect("prod");
    assert!(callers_prod.iter().any(|n| n.label == "main"));
    assert!(callers_prod.iter().all(|n| n.label != "TestInsert"));

    let callers_all = q.callers("Store::Insert", "calls", 2, true).expect("all");
    assert!(callers_all.iter().any(|n| n.label == "TestInsert"));

    let (_, outline) = q.outline("internal/store/store.go").expect("go outline");
    assert!(outline
        .iter()
        .any(|s| s.kind == "interface" && s.name == "Reader"));
    assert!(outline
        .iter()
        .any(|s| s.kind == "struct" && s.name == "Store"));
    assert!(outline
        .iter()
        .any(|s| s.kind == "method" && s.qualified_name == "Store::Insert"));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn kotlin_classes_interfaces_companion_and_tests() {
    let dir = temp_dir("kt");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "src/main/kotlin/Contracts.kt",
        r#"
interface Repository {
    fun load(id: String): String
}

open class BaseRepository {
    fun trace(msg: String) {}
}
"#,
    );
    write(
        &repo,
        "src/main/kotlin/Service.kt",
        r#"
class UserRepository : BaseRepository(), Repository {
    override fun load(id: String): String {
        this.trace(id)
        return id
    }

    companion object {
        fun create(): UserRepository = UserRepository()
    }
}

fun handleRequest(repo: UserRepository): String {
    return repo.load("k1")
}
"#,
    );
    write(
        &repo,
        "src/test/kotlin/ServiceTest.kt",
        r#"
class ServiceTest {
    @Test
    fun loadsUser() {
        val repo = UserRepository()
        handleRequest(repo)
    }
}
"#,
    );

    let report = sync_repository(&repo, &db, &registry).expect("sync kt");
    assert_eq!(report.files_added, 3);

    let q = CodeGraphQuery::open(&db).expect("open query");
    let path = q
        .path("handleRequest", "BaseRepository::trace", "calls", 8)
        .expect("kt path");
    assert!(path.reachable);

    let ctx = q
        .context("UserRepository", false, false)
        .expect("kt context");
    assert!(ctx
        .outgoing
        .iter()
        .any(|e| e.relation_type == "extends" && e.peer_label == "BaseRepository"));
    assert!(ctx
        .outgoing
        .iter()
        .any(|e| e.relation_type == "implements" && e.peer_label == "Repository"));

    let callers_prod = q.callers("handleRequest", "calls", 2, false).expect("prod");
    assert!(callers_prod.is_empty());
    let callers_all = q.callers("handleRequest", "calls", 2, true).expect("all");
    assert!(callers_all.iter().any(|n| n.label.ends_with("loadsUser")));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn swift_protocols_extensions_and_xctest() {
    let dir = temp_dir("swift");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "Sources/Store.swift",
        r#"
protocol Storable {
    func save(id: String)
}

class BaseService {
    func audit(msg: String) {}
}

class UserService: BaseService, Storable {
    func save(id: String) {
        self.audit(msg: id)
    }
}

extension UserService {
    func run(id: String) {
        self.save(id: id)
    }
}

func entrypoint(svc: UserService) {
    svc.run(id: "s1")
}
"#,
    );
    write(
        &repo,
        "Tests/StoreTests.swift",
        r#"
class StoreTests: XCTestCase {
    func testEntrypoint() {
        let svc = UserService()
        entrypoint(svc: svc)
    }
}
"#,
    );

    let report = sync_repository(&repo, &db, &registry).expect("sync swift");
    assert_eq!(report.files_added, 2);

    let q = CodeGraphQuery::open(&db).expect("open query");
    let path = q
        .path("entrypoint", "BaseService::audit", "calls", 8)
        .expect("swift path");
    assert!(path.reachable);

    let ctx = q
        .context("UserService", false, false)
        .expect("swift context");
    assert!(ctx
        .outgoing
        .iter()
        .any(|e| e.relation_type == "extends" && e.peer_label == "BaseService"));
    assert!(ctx
        .outgoing
        .iter()
        .any(|e| e.relation_type == "extends" && e.peer_label == "Storable"));

    let callers_prod = q.callers("entrypoint", "calls", 2, false).expect("prod");
    assert!(callers_prod.is_empty());
    let callers_all = q.callers("entrypoint", "calls", 2, true).expect("all");
    assert!(callers_all
        .iter()
        .any(|n| n.label.ends_with("testEntrypoint")));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn php_namespaces_traits_interfaces_and_phpunit() {
    let dir = temp_dir("php");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "src/Contracts.php",
        r#"<?php
namespace App;

interface RepositoryInterface {
    public function persist(string $id): void;
}

class BaseRepository {
    protected function record(string $msg): void {}
}
"#,
    );
    write(
        &repo,
        "src/UserRepository.php",
        r#"<?php
namespace App;

use App\RepositoryInterface;

trait AuditableTrait {
    public function touch(): void {}
}

class UserRepository extends BaseRepository implements RepositoryInterface {
    public function persist(string $id): void {
        $this->record($id);
    }
}

function handleUser(UserRepository $repo): void {
    $repo->persist("p1");
}
"#,
    );
    write(
        &repo,
        "tests/UserRepositoryTest.php",
        r#"<?php
class UserRepositoryTest extends TestCase {
    public function testHandle(): void {
        $repo = new UserRepository();
        handleUser($repo);
    }
}
"#,
    );

    let report = sync_repository(&repo, &db, &registry).expect("sync php");
    assert_eq!(report.files_added, 3);

    let q = CodeGraphQuery::open(&db).expect("open query");
    let path = q
        .path("handleUser", "BaseRepository::record", "calls", 8)
        .expect("php path");
    assert!(path.reachable);

    let ctx = q
        .context("UserRepository", false, false)
        .expect("php context");
    assert!(ctx
        .outgoing
        .iter()
        .any(|e| e.relation_type == "extends" && e.peer_label == "BaseRepository"));
    assert!(ctx
        .outgoing
        .iter()
        .any(|e| e.relation_type == "implements" && e.peer_label == "RepositoryInterface"));

    let callers_prod = q.callers("handleUser", "calls", 2, false).expect("prod");
    assert!(callers_prod.is_empty());
    let callers_all = q.callers("handleUser", "calls", 2, true).expect("all");
    assert!(callers_all.iter().any(|n| n.label.ends_with("testHandle")));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn polyglot_repo_isolates_calls_by_language_family() {
    let dir = temp_dir("polyglot");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "web/entry.ts",
        "export function runWeb() { process(); }\n",
    );
    write(&repo, "web/worker.ts", "export function process() {}\n");
    write(
        &repo,
        "api/main.go",
        "package main\nfunc runGo() { process() }\nfunc process() {}\n",
    );
    write(
        &repo,
        "ml/job.py",
        "def run_py():\n    process()\n\ndef process():\n    pass\n",
    );

    let report = sync_repository(&repo, &db, &registry).expect("sync polyglot");
    assert_eq!(report.files_added, 4);

    let q = CodeGraphQuery::open(&db).expect("open query");
    let ts_callees = q.callees("runWeb", "calls", 2, false).expect("ts callees");
    assert_eq!(ts_callees.len(), 1);
    assert_eq!(ts_callees[0].rel_path.as_deref(), Some("web/worker.ts"));

    let go_callees = q.callees("runGo", "calls", 2, false).expect("go callees");
    assert_eq!(go_callees.len(), 1);
    assert_eq!(go_callees[0].rel_path.as_deref(), Some("api/main.go"));

    let py_callees = q.callees("run_py", "calls", 2, false).expect("py callees");
    assert_eq!(py_callees.len(), 1);
    assert_eq!(py_callees[0].rel_path.as_deref(), Some("ml/job.py"));

    // Incremental sync touches only the modified language file.
    write(
        &repo,
        "web/worker.ts",
        "export function process() {}\nexport function extra() {}\n",
    );
    let inc = sync_repository(&repo, &db, &registry).expect("inc polyglot");
    assert_eq!(inc.files_added, 0);
    assert_eq!(inc.files_modified, 1);
    assert_eq!(inc.files_unchanged, 3);

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn strict_rejects_parse_errors_while_lenient_skips_and_preserves_watermarks() {
    let dir = temp_dir("lenient");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(&repo, "good.ts", "export function goodFn() {}\n");
    write(&repo, "broken.ts", "export function ( { broken\n");

    // 1. Strict mode fails without creating any indexed_files entries.
    let err = sync_repository(&repo, &db, &registry).expect_err("strict must fail");
    assert!(matches!(err, CodeGraphenError::Parse { .. }));
    let raw_db = CodeGraphDb::open(&db).expect("open db");
    assert!(raw_db.load_indexed_files().expect("files").is_empty());
    drop(raw_db);

    // 2. Lenient mode indexes good.ts, skips broken.ts, and records warning.
    let first = sync_repository_with_options(
        &repo,
        &db,
        &registry,
        SyncOptions {
            lenient: true,
            ..SyncOptions::default()
        },
    )
    .expect("lenient initial sync");
    assert_eq!(first.files_added, 1);
    assert_eq!(first.files_skipped, 1);
    assert_eq!(first.parse_warnings.len(), 1);
    assert_eq!(first.parse_warnings[0].rel_path, "broken.ts");

    let raw_db = CodeGraphDb::open(&db).expect("open db");
    let files = raw_db.load_indexed_files().expect("files");
    assert!(files.contains_key("good.ts"));
    assert!(!files.contains_key("broken.ts"));
    let good_sha_v1 = files["good.ts"].sha256.clone();
    drop(raw_db);

    // 3. Break already-indexed good.ts and add healthy second.ts under lenient mode:
    //    good.ts keeps its old watermark and old symbol, while second.ts is indexed.
    write(&repo, "good.ts", "export function {{{ invalid\n");
    write(&repo, "second.ts", "export function secondFn() {}\n");
    let second = sync_repository_with_options(
        &repo,
        &db,
        &registry,
        SyncOptions {
            lenient: true,
            ..SyncOptions::default()
        },
    )
    .expect("lenient incremental sync");
    assert_eq!(second.files_added, 1);
    assert_eq!(second.files_modified, 0);
    assert_eq!(second.files_skipped, 2);

    let raw_db = CodeGraphDb::open(&db).expect("open db");
    let files = raw_db.load_indexed_files().expect("files");
    assert_eq!(files["good.ts"].sha256, good_sha_v1);
    assert!(files.contains_key("second.ts"));
    drop(raw_db);

    let q = CodeGraphQuery::open(&db).expect("open query");
    assert!(q.context("goodFn", false, false).is_ok());
    assert!(q.context("secondFn", false, false).is_ok());

    // 4. Fix both files and run strict sync: everything converges cleanly.
    write(&repo, "good.ts", "export function goodFnV2() {}\n");
    write(&repo, "broken.ts", "export function fixedFn() {}\n");
    let final_sync = sync_repository(&repo, &db, &registry).expect("strict recovery sync");
    assert_eq!(final_sync.files_added, 1);
    assert_eq!(final_sync.files_modified, 1);
    assert_eq!(final_sync.files_unchanged, 1);
    assert_eq!(final_sync.files_skipped, 0);

    let q = CodeGraphQuery::open(&db).expect("open query");
    assert!(q.context("goodFnV2", false, false).is_ok());
    assert!(q.context("fixedFn", false, false).is_ok());

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cli_and_mcp_support_lenient_flag() {
    let bin = env!("CARGO_BIN_EXE_codegraphen");
    let dir = temp_dir("cli_mcp_lenient");
    let repo = dir.join("repo");
    let db = dir.join("index.db");

    write(&repo, "ok.py", "def healthy():\n    return 1\n");
    write(&repo, "bad.py", "def broken(:\n");

    // CLI strict fails.
    let strict = Command::new(bin)
        .args([
            "--db",
            db.to_str().unwrap(),
            "index",
            repo.to_str().unwrap(),
        ])
        .output()
        .expect("run strict cli");
    assert!(!strict.status.success());

    // CLI --lenient succeeds with skipped warning.
    let lenient = Command::new(bin)
        .args([
            "--db",
            db.to_str().unwrap(),
            "--json",
            "index",
            "--lenient",
            repo.to_str().unwrap(),
        ])
        .output()
        .expect("run lenient cli");
    assert!(
        lenient.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&lenient.stderr)
    );
    let report: Value = serde_json::from_slice(&lenient.stdout).expect("json report");
    assert_eq!(report["files_added"], 1);
    assert_eq!(report["files_skipped"], 1);

    // MCP codegraph_sync with lenient: true succeeds and reports warning.
    let mut child = Command::new(bin)
        .args(["--db", db.to_str().unwrap(), "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn mcp");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "codegraph_sync",
            "arguments": { "repo": repo.to_str().unwrap(), "lenient": true }
        }
    });
    writeln!(stdin, "{req}").expect("write mcp");
    stdin.flush().expect("flush mcp");
    let mut line = String::new();
    stdout.read_line(&mut line).expect("read mcp");
    let resp: Value = serde_json::from_str(&line).expect("parse mcp");
    assert_eq!(resp["result"]["isError"], false);
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("skipped: 1"), "unexpected text: {text}");
    assert!(text.contains("bad.py"), "unexpected text: {text}");

    drop(stdin);
    let _ = child.wait();
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn elixir_modules_arity_pipes_protocols_behaviours_and_exunit() {
    let dir = temp_dir("elixir");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "lib/my_app/storage.ex",
        r#"defmodule MyApp.Storage do
  @callback load(term()) :: {:ok, term()} | :error
end

defprotocol MyApp.Serializable do
  def serialize(data)
end
"#,
    );
    write(
        &repo,
        "lib/my_app/accounts/user.ex",
        r#"defmodule MyApp.Accounts.User do
  @behaviour MyApp.Storage
  defstruct [:id, :name]

  def create(attrs) do
    attrs |> sum()
  end

  def sum(items), do: sum(items, 0)
  defp sum([], acc), do: acc
  defp sum([h | t], acc), do: sum(t, h + acc)

  def fetch(id, opts \\ []) do
    # _old = System.get_env("OLD_COMMENTED_KEY")
    _env = System.get_env("MY_APP_API_KEY")
    {id, opts}
  end

  def strict(id, opts), do: {id, opts}

  def load(id), do: fetch(id)

  defdelegate lookup(id), to: __MODULE__, as: :fetch
end
"#,
    );
    write(
        &repo,
        "lib/my_app/billing/user.ex",
        r#"defmodule MyApp.Billing.User do
  def create(attrs), do: {:billing, attrs}
end
"#,
    );
    write(
        &repo,
        "lib/my_app/service.ex",
        r#"defmodule MyApp.Service do
  alias MyApp.Accounts.User

  def register(attrs) do
    attrs
    |> User.create()
  end

  def load_user(id) do
    User.fetch(id)
  end

  def bad_strict_call(id) do
    User.strict(id)
  end

  def capture_ref do
    &User.create/1
  end

  def capture_strict do
    &User.strict/1
  end
end

defimpl MyApp.Serializable, for: MyApp.Accounts.User do
  def serialize(user), do: user.name
end
"#,
    );
    write(
        &repo,
        "test/my_app/service_test.exs",
        r#"defmodule MyApp.ServiceTest do
  use ExUnit.Case, async: true
  alias MyApp.Service

  describe "register/1" do
    test "creates an account user" do
      assert Service.register([1, 2, 3]) == 6
    end
  end
end
"#,
    );

    let report = sync_repository(&repo, &db, &registry).expect("sync elixir");
    assert_eq!(report.files_added, 5);

    let q = CodeGraphQuery::open(&db).expect("open query");

    // Search locates arity-qualified Elixir symbols.
    let sum_hits = q
        .search("sum", Some("function"), None, false, 10)
        .expect("search sum");
    assert!(
        sum_hits.iter().any(|h| h.label.ends_with("sum/1"))
            && sum_hits.iter().any(|h| h.label.ends_with("sum/2")),
        "expected both sum/1 and sum/2 in {sum_hits:?}"
    );

    // Multi-segment disambiguation: Service.register -> Accounts.User.create/1, NOT Billing.User.create/1.
    let reg_callees = q
        .callees(
            "sym:lib/my_app/service.ex:function:MyApp::Service::register/1",
            "calls",
            1,
            false,
        )
        .expect("register callees");
    assert!(
        reg_callees
            .iter()
            .any(|n| n.label == "MyApp::Accounts::User::create/1"),
        "expected Accounts::User::create/1 in {reg_callees:?}"
    );
    assert!(
        !reg_callees
            .iter()
            .any(|n| n.label == "MyApp::Billing::User::create/1"),
        "must not resolve to Billing::User::create/1: {reg_callees:?}"
    );

    // Arity separation: sum/1 -> sum/2.
    let sum1_callees = q
        .callees(
            "sym:lib/my_app/accounts/user.ex:function:MyApp::Accounts::User::sum/1",
            "calls",
            1,
            false,
        )
        .expect("sum/1 callees");
    assert!(
        sum1_callees
            .iter()
            .any(|n| n.label == "MyApp::Accounts::User::sum/2"),
        "expected sum/1 -> sum/2 in {sum1_callees:?}"
    );

    // Default-arg cross-file resolution: User.fetch(id) -> User::fetch/2.
    let load_callees = q
        .callees(
            "sym:lib/my_app/service.ex:function:MyApp::Service::load_user/1",
            "calls",
            1,
            false,
        )
        .expect("load_user callees");
    assert!(
        load_callees
            .iter()
            .any(|n| n.label == "MyApp::Accounts::User::fetch/2"),
        "expected default-arg fallback to User::fetch/2 in {load_callees:?}"
    );

    // Call path traverses from ExUnit test down to Accounts::User::sum/2.
    let path = q
        .path(
            "sym:test/my_app/service_test.exs:function:MyApp::ServiceTest::test:register/1: creates an account user",
            "sym:lib/my_app/accounts/user.ex:function:MyApp::Accounts::User::sum/2",
            "calls",
            8,
        )
        .expect("elixir path");
    assert!(
        path.reachable,
        "expected reachable path from ExUnit test to sum/2"
    );

    // @behaviour implements edge resolves to defmodule MyApp.Storage.
    let user_ctx = q
        .context("MyApp::Accounts::User", false, false)
        .expect("user context");
    assert!(
        user_ctx
            .outgoing
            .iter()
            .any(|e| e.relation_type == "implements" && e.peer_label == "MyApp::Storage"),
        "expected implements MyApp::Storage in {:?}",
        user_ctx.outgoing
    );

    // defimpl implements_method edge resolves to protocol method.
    let impl_ctx = q
        .context(
            "sym:lib/my_app/service.ex:method:MyApp::Accounts::User[MyApp.Serializable]::serialize/1",
            false,
            false,
        )
        .expect("defimpl context");
    assert!(
        impl_ctx.outgoing.iter().any(|e| {
            e.relation_type == "implements_method"
                && e.peer_label == "MyApp::Serializable::serialize/1"
        }),
        "expected implements_method edge in {:?}",
        impl_ctx.outgoing
    );

    // ExUnit test linkage in callers/impact.
    let prod_callers = q
        .callers(
            "sym:lib/my_app/accounts/user.ex:function:MyApp::Accounts::User::create/1",
            "calls",
            2,
            false,
        )
        .expect("prod callers");
    assert!(!prod_callers.iter().any(|n| n.label.contains("test:")));
    let all_callers = q
        .callers(
            "sym:lib/my_app/accounts/user.ex:function:MyApp::Accounts::User::create/1",
            "calls",
            2,
            true,
        )
        .expect("all callers");
    assert!(
        all_callers
            .iter()
            .any(|n| n.label.contains("creates an account user")),
        "expected ExUnit test in callers: {all_callers:?}"
    );

    // Environment boundary extraction picks up System.get_env("MY_APP_API_KEY")
    // and ignores commented-out `# _old = System.get_env("OLD_COMMENTED_KEY")`.
    let env_hits = q
        .search("MY_APP_API_KEY", None, None, false, 10)
        .expect("search env boundary");
    assert!(
        env_hits.iter().any(|h| h.label.contains("MY_APP_API_KEY")),
        "expected MY_APP_API_KEY env boundary cell in {env_hits:?}"
    );
    let old_env_hits = q
        .search("OLD_COMMENTED_KEY", None, None, false, 10)
        .expect("search commented env boundary");
    assert!(
        old_env_hits.is_empty(),
        "commented-out env key must not be indexed: {old_env_hits:?}"
    );

    // Calling User.strict(id) without declared defaults must NOT resolve to User::strict/2.
    let strict_callees = q
        .callees(
            "sym:lib/my_app/service.ex:function:MyApp::Service::bad_strict_call/1",
            "calls",
            1,
            false,
        )
        .expect("bad_strict_call callees");
    assert!(
        !strict_callees
            .iter()
            .any(|n| n.label == "MyApp::Accounts::User::strict/2"),
        "strict/2 without defaults must not bind from strict/1: {strict_callees:?}"
    );
    let cap_strict_ctx = q
        .context(
            "sym:lib/my_app/service.ex:function:MyApp::Service::capture_strict/0",
            false,
            false,
        )
        .expect("capture_strict context");
    assert!(
        !cap_strict_ctx.outgoing.iter().any(|e| {
            e.relation_type == "references" && e.peer_label == "MyApp::Accounts::User::strict/2"
        }),
        "capture_strict/0 must not reference strict/2 before default arg exists: {:?}",
        cap_strict_ctx.outgoing
    );

    // Incremental sync touching only service.ex preserves User.fetch/1 -> User::fetch/2
    // via persisted min_arity metadata in SQLite mod_path_aliases.
    write(
        &repo,
        "lib/my_app/service.ex",
        r#"defmodule MyApp.Service do
  alias MyApp.Accounts.User

  def register(attrs) do
    attrs
    |> User.create()
  end

  def load_user(id) do
    User.fetch(id)
  end

  def load_user_again(id) do
    User.fetch(id)
  end

  def bad_strict_call(id) do
    User.strict(id)
  end

  def capture_ref do
    &User.create/1
  end

  def capture_strict do
    &User.strict/1
  end
end

defimpl MyApp.Serializable, for: MyApp.Accounts.User do
  def serialize(user), do: user.name
end
"#,
    );
    let inc = sync_repository(&repo, &db, &registry).expect("incremental sync elixir");
    assert_eq!(inc.files_modified, 1);
    assert_eq!(inc.files_unchanged, 4);
    let q_inc = CodeGraphQuery::open(&db).expect("reopen query after incremental sync");
    let inc_load_callees = q_inc
        .callees(
            "sym:lib/my_app/service.ex:function:MyApp::Service::load_user_again/1",
            "calls",
            1,
            false,
        )
        .expect("load_user_again callees");
    assert!(
        inc_load_callees
            .iter()
            .any(|n| n.label == "MyApp::Accounts::User::fetch/2"),
        "expected persisted default-arg fallback after incremental sync: {inc_load_callees:?}"
    );

    // Struct literal and defimpl target references resolve to the struct cell (non-callable).
    let file_ctx = q_inc
        .context("file:lib/my_app/service.ex", false, false)
        .expect("service file context");
    assert!(
        file_ctx.outgoing.iter().any(|e| {
            e.relation_type == "references" && e.peer_label == "MyApp::Accounts::User"
        }),
        "expected defimpl reference to MyApp::Accounts::User struct in {:?}",
        file_ctx.outgoing
    );

    // Incremental sync adding a default argument to an existing strict/2 rebinds
    // the unchanged caller Service.bad_strict_call/1 -> User::strict/2.
    write(
        &repo,
        "lib/my_app/accounts/user.ex",
        r#"defmodule MyApp.Accounts.User do
  @behaviour MyApp.Storage
  defstruct [:id, :name]

  def create(attrs) do
    attrs |> sum()
  end

  def sum(items), do: sum(items, 0)
  defp sum([], acc), do: acc
  defp sum([h | t], acc), do: sum(t, h + acc)

  def fetch(id, opts \\ []) do
    # _old = System.get_env("OLD_COMMENTED_KEY")
    _env = System.get_env("MY_APP_API_KEY")
    {id, opts}
  end

  def strict(id, opts \\ []), do: {id, opts}

  def load(id), do: fetch(id)

  defdelegate lookup(id), to: __MODULE__, as: :fetch
end
"#,
    );
    sync_repository(&repo, &db, &registry).expect("sync after adding default arg");
    let q_widened = CodeGraphQuery::open(&db).expect("reopen query after default arg widened");
    let widened_callees = q_widened
        .callees(
            "sym:lib/my_app/service.ex:function:MyApp::Service::bad_strict_call/1",
            "calls",
            1,
            false,
        )
        .expect("widened bad_strict_call callees");
    assert!(
        widened_callees
            .iter()
            .any(|n| n.label == "MyApp::Accounts::User::strict/2"),
        "expected unchanged caller to rebind after default arg added: {widened_callees:?}"
    );
    let widened_cap_ctx = q_widened
        .context(
            "sym:lib/my_app/service.ex:function:MyApp::Service::capture_strict/0",
            false,
            false,
        )
        .expect("widened capture_strict context");
    assert!(
        widened_cap_ctx.outgoing.iter().any(|e| {
            e.relation_type == "references" && e.peer_label == "MyApp::Accounts::User::strict/2"
        }),
        "expected unchanged capture_strict/0 to rebind after default arg added: {:?}",
        widened_cap_ctx.outgoing
    );

    // Adding a brand-new function (no defaults) rebinds an unchanged `&Mod.fun/1` capture
    // in another file, and `@behaviour` resolves to struct-owning modules (`code.struct`).
    write(
        &repo,
        "lib/my_app/struct_beh.ex",
        r#"defmodule MyApp.StructBeh do
  defstruct [:name]
  @callback run(term()) :: :ok
end

defmodule MyApp.StructBehImpl do
  @behaviour MyApp.StructBeh
  def run(_), do: :ok
end
"#,
    );
    write(
        &repo,
        "lib/my_app/capture_holder.ex",
        r#"defmodule MyApp.CaptureHolder do
  alias MyApp.LateTarget
  def ref, do: &LateTarget.ping/1
end
"#,
    );
    sync_repository(&repo, &db, &registry).expect("sync before LateTarget exists");
    let q_beh = CodeGraphQuery::open(&db).expect("open query for struct behaviour");
    let beh_ctx = q_beh
        .context("MyApp::StructBehImpl", false, false)
        .expect("struct behaviour impl context");
    assert!(
        beh_ctx
            .outgoing
            .iter()
            .any(|e| e.relation_type == "implements" && e.peer_label == "MyApp::StructBeh"),
        "expected implements MyApp::StructBeh (code.struct) in {:?}",
        beh_ctx.outgoing
    );

    write(
        &repo,
        "lib/my_app/late_target.ex",
        r#"defmodule MyApp.LateTarget do
  def ping(x), do: x
end
"#,
    );
    sync_repository(&repo, &db, &registry).expect("sync after LateTarget added");
    let q_late = CodeGraphQuery::open(&db).expect("open query after LateTarget added");
    let late_ctx = q_late
        .context(
            "sym:lib/my_app/capture_holder.ex:function:MyApp::CaptureHolder::ref/0",
            false,
            false,
        )
        .expect("capture_holder context");
    assert!(
        late_ctx.outgoing.iter().any(|e| {
            e.relation_type == "references" && e.peer_label == "MyApp::LateTarget::ping/1"
        }),
        "expected unchanged capture to rebind after LateTarget.ping/1 added: {:?}",
        late_ctx.outgoing
    );

    // Adding a brand-new struct file rebinds an unchanged `%MyApp.LateStruct{}` literal.
    write(
        &repo,
        "lib/my_app/struct_holder.ex",
        r#"defmodule MyApp.StructHolder do
  alias MyApp.LateStruct
  def build, do: %LateStruct{id: 1}
end
"#,
    );
    sync_repository(&repo, &db, &registry).expect("sync before LateStruct exists");
    write(
        &repo,
        "lib/my_app/late_struct.ex",
        r#"defmodule MyApp.LateStruct do
  defstruct [:id]
end
"#,
    );
    sync_repository(&repo, &db, &registry).expect("sync after LateStruct added");
    let q_struct = CodeGraphQuery::open(&db).expect("open query after LateStruct added");
    let struct_ctx = q_struct
        .context(
            "sym:lib/my_app/struct_holder.ex:function:MyApp::StructHolder::build/0",
            false,
            false,
        )
        .expect("struct_holder context");
    assert!(
        struct_ctx
            .outgoing
            .iter()
            .any(|e| e.relation_type == "references" && e.peer_label == "MyApp::LateStruct"),
        "expected unchanged struct literal to rebind after LateStruct added: {:?}",
        struct_ctx.outgoing
    );

    // Adding a new method to an existing protocol rebinds an unchanged `defimpl` file's
    // `implements_method` edge on incremental sync.
    write(
        &repo,
        "lib/my_app/proto_ext.ex",
        r#"defprotocol MyApp.TagProto do
  def base(data)
end
"#,
    );
    write(
        &repo,
        "lib/my_app/proto_ext_impl.ex",
        r#"defimpl MyApp.TagProto, for: MyApp.Accounts.User do
  def base(u), do: u.id
  def tag(u), do: u.name
end
"#,
    );
    sync_repository(&repo, &db, &registry).expect("sync before protocol method added");
    write(
        &repo,
        "lib/my_app/proto_ext.ex",
        r#"defprotocol MyApp.TagProto do
  def base(data)
  def tag(data)
end
"#,
    );
    sync_repository(&repo, &db, &registry).expect("sync after protocol method added");
    let q_proto = CodeGraphQuery::open(&db).expect("open query after protocol method added");
    let tag_impl_ctx = q_proto
        .context(
            "sym:lib/my_app/proto_ext_impl.ex:method:MyApp::Accounts::User[MyApp.TagProto]::tag/1",
            false,
            false,
        )
        .expect("proto impl tag context");
    assert!(
        tag_impl_ctx.outgoing.iter().any(|e| {
            e.relation_type == "implements_method" && e.peer_label == "MyApp::TagProto::tag/1"
        }),
        "expected unchanged defimpl to rebind implements_method after protocol method added: {:?}",
        tag_impl_ctx.outgoing
    );

    // Cross-file `import ..., only: :functions` vs `only: :macros`, plus incremental rebinding
    // when a target switches between `defmacro` and `def`.
    write(
        &repo,
        "lib/my_app/kind_lib.ex",
        r#"defmodule MyApp.KindLib do
  def fun_op(x), do: x
  defmacro mac_op(x), do: x
end
"#,
    );
    write(
        &repo,
        "lib/my_app/kind_fn_caller.ex",
        r#"defmodule MyApp.KindFnCaller do
  import MyApp.KindLib, only: :functions

  def run(x) do
    fun_op(x)
    mac_op(x)
  end
end
"#,
    );
    write(
        &repo,
        "lib/my_app/kind_mac_caller.ex",
        r#"defmodule MyApp.KindMacCaller do
  import MyApp.KindLib, only: :macros

  def run(x) do
    fun_op(x)
    mac_op(x)
  end
end
"#,
    );
    sync_repository(&repo, &db, &registry).expect("sync kind_lib initial");
    let q_kind1 = CodeGraphQuery::open(&db).expect("open query kind_lib initial");
    let fn_ctx1 = q_kind1
        .context(
            "sym:lib/my_app/kind_fn_caller.ex:function:MyApp::KindFnCaller::run/1",
            false,
            false,
        )
        .expect("kind_fn_caller context");
    assert!(
        fn_ctx1
            .outgoing
            .iter()
            .any(|e| e.relation_type == "calls" && e.peer_label == "MyApp::KindLib::fun_op/1"),
        "expected only: :functions caller to resolve fun_op/1: {:?}",
        fn_ctx1.outgoing
    );
    assert!(
        !fn_ctx1.outgoing.iter().any(|e| {
            e.relation_type == "calls"
                && e.peer_id.starts_with("sym:")
                && e.peer_label == "MyApp::KindLib::mac_op/1"
        }),
        "expected only: :functions caller NOT to bind macro mac_op/1: {:?}",
        fn_ctx1.outgoing
    );
    let mac_ctx1 = q_kind1
        .context(
            "sym:lib/my_app/kind_mac_caller.ex:function:MyApp::KindMacCaller::run/1",
            false,
            false,
        )
        .expect("kind_mac_caller context");
    assert!(
        mac_ctx1
            .outgoing
            .iter()
            .any(|e| e.relation_type == "calls" && e.peer_label == "MyApp::KindLib::mac_op/1"),
        "expected only: :macros caller to resolve mac_op/1: {:?}",
        mac_ctx1.outgoing
    );
    assert!(
        !mac_ctx1.outgoing.iter().any(|e| {
            e.relation_type == "calls"
                && e.peer_id.starts_with("sym:")
                && e.peer_label == "MyApp::KindLib::fun_op/1"
        }),
        "expected only: :macros caller NOT to bind function fun_op/1: {:?}",
        mac_ctx1.outgoing
    );

    // Flip `defmacro mac_op` -> `def mac_op` and `def fun_op` -> `defmacro fun_op`;
    // unchanged callers must rebind automatically.
    write(
        &repo,
        "lib/my_app/kind_lib.ex",
        r#"defmodule MyApp.KindLib do
  defmacro fun_op(x), do: x
  def mac_op(x), do: x
end
"#,
    );
    sync_repository(&repo, &db, &registry).expect("sync kind_lib flipped");
    let q_kind2 = CodeGraphQuery::open(&db).expect("open query kind_lib flipped");
    let fn_ctx2 = q_kind2
        .context(
            "sym:lib/my_app/kind_fn_caller.ex:function:MyApp::KindFnCaller::run/1",
            false,
            false,
        )
        .expect("kind_fn_caller context after flip");
    assert!(
        fn_ctx2.outgoing.iter().any(|e| {
            e.relation_type == "calls"
                && e.peer_id.starts_with("sym:")
                && e.peer_label == "MyApp::KindLib::mac_op/1"
        }),
        "expected only: :functions caller to rebind to mac_op/1 after defmacro->def: {:?}",
        fn_ctx2.outgoing
    );
    assert!(
        !fn_ctx2.outgoing.iter().any(|e| {
            e.relation_type == "calls"
                && e.peer_id.starts_with("sym:")
                && e.peer_label == "MyApp::KindLib::fun_op/1"
        }),
        "expected only: :functions caller to unbind fun_op/1 after def->defmacro: {:?}",
        fn_ctx2.outgoing
    );
    let mac_ctx2 = q_kind2
        .context(
            "sym:lib/my_app/kind_mac_caller.ex:function:MyApp::KindMacCaller::run/1",
            false,
            false,
        )
        .expect("kind_mac_caller context after flip");
    assert!(
        mac_ctx2.outgoing.iter().any(|e| {
            e.relation_type == "calls"
                && e.peer_id.starts_with("sym:")
                && e.peer_label == "MyApp::KindLib::fun_op/1"
        }),
        "expected only: :macros caller to rebind to fun_op/1 after def->defmacro: {:?}",
        mac_ctx2.outgoing
    );
    assert!(
        !mac_ctx2.outgoing.iter().any(|e| {
            e.relation_type == "calls"
                && e.peer_id.starts_with("sym:")
                && e.peer_label == "MyApp::KindLib::mac_op/1"
        }),
        "expected only: :macros caller to unbind mac_op/1 after defmacro->def: {:?}",
        mac_ctx2.outgoing
    );

    // Cross-file custom sigil syntax `~p"/users"` resolves through `import ..., only: :sigils`.
    write(
        &repo,
        "lib/my_app/custom_sigils.ex",
        r#"defmodule MyApp.CustomSigils do
  def sigil_p(path, _mods), do: path
end
"#,
    );
    write(
        &repo,
        "lib/my_app/sigil_user.ex",
        r#"defmodule MyApp.SigilUser do
  import MyApp.CustomSigils, only: :sigils
  def route, do: ~p"/users"
end
"#,
    );
    sync_repository(&repo, &db, &registry).expect("sync custom sigils");
    let q_sig = CodeGraphQuery::open(&db).expect("open query custom sigils");
    let sig_ctx = q_sig
        .context(
            "sym:lib/my_app/sigil_user.ex:function:MyApp::SigilUser::route/0",
            false,
            false,
        )
        .expect("sigil_user context");
    assert!(
        sig_ctx.outgoing.iter().any(|e| {
            e.relation_type == "calls"
                && e.peer_id.starts_with("sym:")
                && e.peer_label == "MyApp::CustomSigils::sigil_p/2"
        }),
        "expected ~p\"/users\" to resolve to MyApp::CustomSigils::sigil_p/2: {:?}",
        sig_ctx.outgoing
    );

    // Bidirectional `use ExUnit.Case` (`is_test` toggle) outside `test/` must match a fresh sync
    // for both `calls` and `&Mod.fun/1` `references` on an unchanged production caller.
    let target_prod = r#"defmodule MyApp.ToggleTarget do
  def ping(x), do: x
end
"#;
    let target_test = r#"defmodule MyApp.ToggleTarget do
  use ExUnit.Case
  def ping(x), do: x
end
"#;
    write(&repo, "lib/my_app/toggle_target.ex", target_prod);
    write(
        &repo,
        "lib/my_app/toggle_caller.ex",
        r#"defmodule MyApp.ToggleCaller do
  alias MyApp.ToggleTarget
  def run(x) do
    f = &ToggleTarget.ping/1
    ToggleTarget.ping(x)
    f
  end
end
"#,
    );
    let edge_sig = |db_path: &std::path::Path| -> Vec<(String, String, bool)> {
        let q = CodeGraphQuery::open(db_path).expect("open query for edge_sig");
        let ctx = q
            .context(
                "sym:lib/my_app/toggle_caller.ex:function:MyApp::ToggleCaller::run/1",
                false,
                false,
            )
            .expect("toggle_caller context");
        let mut sigs: Vec<(String, String, bool)> = ctx
            .outgoing
            .into_iter()
            .filter(|e| matches!(e.relation_type.as_str(), "calls" | "references"))
            .map(|e| (e.relation_type, e.peer_label, e.peer_id.starts_with("sym:")))
            .collect();
        sigs.sort();
        sigs
    };
    let fresh_sig = |tag: &str| -> Vec<(String, String, bool)> {
        let fresh_db_path = dir.join(format!("fresh_{tag}.db"));
        sync_repository(&repo, &fresh_db_path, &registry).expect("fresh sync");
        let sig = edge_sig(&fresh_db_path);
        let _ = fs::remove_file(&fresh_db_path);
        sig
    };

    sync_repository(&repo, &db, &registry).expect("sync toggle prod");
    let prod_inc = edge_sig(&db);
    assert!(
        prod_inc.contains(&(
            "calls".to_owned(),
            "MyApp::ToggleTarget::ping/1".to_owned(),
            true
        )) && prod_inc.contains(&(
            "references".to_owned(),
            "MyApp::ToggleTarget::ping/1".to_owned(),
            true
        )),
        "expected prod caller to bind calls and references: {prod_inc:?}"
    );
    assert_eq!(prod_inc, fresh_sig("prod"));

    // Flip `false -> true` (add `use ExUnit.Case`).
    write(&repo, "lib/my_app/toggle_target.ex", target_test);
    sync_repository(&repo, &db, &registry).expect("sync toggle to test");
    let test_inc = edge_sig(&db);
    assert!(
        !test_inc.contains(&(
            "calls".to_owned(),
            "MyApp::ToggleTarget::ping/1".to_owned(),
            true
        )) && !test_inc.contains(&(
            "references".to_owned(),
            "MyApp::ToggleTarget::ping/1".to_owned(),
            true
        )),
        "expected prod caller to unbind when target becomes ExUnit.Case: {test_inc:?}"
    );
    assert_eq!(test_inc, fresh_sig("test"));

    // Flip `true -> false` (remove `use ExUnit.Case`).
    write(&repo, "lib/my_app/toggle_target.ex", target_prod);
    sync_repository(&repo, &db, &registry).expect("sync toggle back to prod");
    let back_inc = edge_sig(&db);
    assert!(
        back_inc.contains(&(
            "calls".to_owned(),
            "MyApp::ToggleTarget::ping/1".to_owned(),
            true
        )) && back_inc.contains(&(
            "references".to_owned(),
            "MyApp::ToggleTarget::ping/1".to_owned(),
            true
        )),
        "expected prod caller to rebind when target reverts to prod: {back_inc:?}"
    );
    assert_eq!(back_inc, fresh_sig("back"));

    // Cross-file operator resolution: `import MyApp.OpsLib, only: [~>: 2]` + `a ~> b`.
    write(
        &repo,
        "lib/my_app/ops_lib.ex",
        r#"defmodule MyApp.OpsLib do
  def left ~> right, do: {left, right}
end
"#,
    );
    write(
        &repo,
        "lib/my_app/ops_user.ex",
        r#"defmodule MyApp.OpsUser do
  import MyApp.OpsLib, only: [~>: 2]
  def combine(a, b), do: a ~> b
end
"#,
    );
    sync_repository(&repo, &db, &registry).expect("sync ops_lib");
    let q_ops = CodeGraphQuery::open(&db).expect("open query ops_lib");
    let ops_ctx = q_ops
        .context(
            "sym:lib/my_app/ops_user.ex:function:MyApp::OpsUser::combine/2",
            false,
            false,
        )
        .expect("ops_user context");
    assert!(
        ops_ctx.outgoing.iter().any(|e| {
            e.relation_type == "calls"
                && e.peer_id.starts_with("sym:")
                && e.peer_label == "MyApp::OpsLib::~>/2"
        }),
        "expected a ~> b to resolve to MyApp::OpsLib::~>/2: {:?}",
        ops_ctx.outgoing
    );

    // Bidirectional `defprotocol` <-> `defmodule` (`@callback`) owner-kind transition must
    // rebind unchanged callers and match a fresh sync for both `calls` and `&Proto.run/1`.
    let as_proto = r#"defprotocol MyApp.FlipProto do
  def run(x)
end
"#;
    let as_beh = r#"defmodule MyApp.FlipProto do
  @callback run(term()) :: term()
end
"#;
    write(&repo, "lib/my_app/flip_proto.ex", as_proto);
    write(
        &repo,
        "lib/my_app/flip_caller.ex",
        r#"defmodule MyApp.FlipCaller do
  alias MyApp.FlipProto
  def go(x) do
    f = &FlipProto.run/1
    FlipProto.run(x)
    f
  end
end
"#,
    );
    let flip_sig = |db_path: &std::path::Path| -> Vec<(String, String, bool)> {
        let q = CodeGraphQuery::open(db_path).expect("open query for flip_sig");
        let ctx = q
            .context(
                "sym:lib/my_app/flip_caller.ex:function:MyApp::FlipCaller::go/1",
                false,
                false,
            )
            .expect("flip_caller context");
        let mut sigs: Vec<(String, String, bool)> = ctx
            .outgoing
            .into_iter()
            .filter(|e| matches!(e.relation_type.as_str(), "calls" | "references"))
            .map(|e| (e.relation_type, e.peer_label, e.peer_id.starts_with("sym:")))
            .collect();
        sigs.sort();
        sigs
    };
    let fresh_flip = |tag: &str| -> Vec<(String, String, bool)> {
        let p = dir.join(format!("fresh_flip_{tag}.db"));
        sync_repository(&repo, &p, &registry).expect("fresh flip sync");
        let sig = flip_sig(&p);
        let _ = fs::remove_file(&p);
        sig
    };

    sync_repository(&repo, &db, &registry).expect("sync flip as protocol");
    let proto_inc = flip_sig(&db);
    assert!(
        proto_inc.contains(&(
            "calls".to_owned(),
            "MyApp::FlipProto::run/1".to_owned(),
            true
        )) && proto_inc.contains(&(
            "references".to_owned(),
            "MyApp::FlipProto::run/1".to_owned(),
            true
        )),
        "expected protocol caller to bind calls and references: {proto_inc:?}"
    );
    assert_eq!(proto_inc, fresh_flip("proto"));

    write(&repo, "lib/my_app/flip_proto.ex", as_beh);
    sync_repository(&repo, &db, &registry).expect("sync flip as behaviour");
    let beh_inc = flip_sig(&db);
    assert!(
        !beh_inc.contains(&(
            "calls".to_owned(),
            "MyApp::FlipProto::run/1".to_owned(),
            true
        )) && !beh_inc.contains(&(
            "references".to_owned(),
            "MyApp::FlipProto::run/1".to_owned(),
            true
        )),
        "expected caller to unbind when protocol becomes behaviour callback: {beh_inc:?}"
    );
    assert_eq!(beh_inc, fresh_flip("beh"));

    write(&repo, "lib/my_app/flip_proto.ex", as_proto);
    sync_repository(&repo, &db, &registry).expect("sync flip back to protocol");
    let proto_back = flip_sig(&db);
    assert!(
        proto_back.contains(&(
            "calls".to_owned(),
            "MyApp::FlipProto::run/1".to_owned(),
            true
        )) && proto_back.contains(&(
            "references".to_owned(),
            "MyApp::FlipProto::run/1".to_owned(),
            true
        )),
        "expected caller to rebind when behaviour reverts to protocol: {proto_back:?}"
    );
    assert_eq!(proto_back, fresh_flip("proto_back"));

    // Private visibility (`defp` <-> `def`): remote calls and imports MUST NOT bind `defp`,
    // while same-file local calls DO bind `defp`; flipping `defp` <-> `def` must match fresh sync.
    let secret_priv = r#"defmodule MyApp.VisMod do
  defp secret(x), do: x
  def entry(x), do: secret(x)
end
"#;
    let secret_pub = r#"defmodule MyApp.VisMod do
  def secret(x), do: x
  def entry(x), do: secret(x)
end
"#;
    write(&repo, "lib/my_app/vis_mod.ex", secret_priv);
    write(
        &repo,
        "lib/my_app/vis_caller.ex",
        r#"defmodule MyApp.VisCaller do
  alias MyApp.VisMod
  import MyApp.VisMod

  def via_remote(x), do: VisMod.secret(x)
  def via_import(x), do: secret(x)
end
"#,
    );
    let vis_sig = |db_path: &std::path::Path| -> Vec<(String, String, String, bool)> {
        let q = CodeGraphQuery::open(db_path).expect("open query for vis_sig");
        let mut out = Vec::new();
        for caller in [
            "sym:lib/my_app/vis_mod.ex:function:MyApp::VisMod::entry/1",
            "sym:lib/my_app/vis_caller.ex:function:MyApp::VisCaller::via_remote/1",
            "sym:lib/my_app/vis_caller.ex:function:MyApp::VisCaller::via_import/1",
        ] {
            let ctx = q.context(caller, false, false).expect("vis caller context");
            for e in ctx.outgoing {
                if e.relation_type == "calls" || e.relation_type == "possible_calls" {
                    out.push((
                        caller.to_owned(),
                        e.relation_type,
                        e.peer_label,
                        e.peer_id.starts_with("sym:"),
                    ));
                }
            }
        }
        out.sort();
        out
    };
    let fresh_vis = |tag: &str| -> Vec<(String, String, String, bool)> {
        let p = dir.join(format!("fresh_vis_{tag}.db"));
        sync_repository(&repo, &p, &registry).expect("fresh vis sync");
        let sig = vis_sig(&p);
        let _ = fs::remove_file(&p);
        sig
    };

    sync_repository(&repo, &db, &registry).expect("sync vis private");
    let v_priv = vis_sig(&db);
    assert!(v_priv.contains(&(
        "sym:lib/my_app/vis_mod.ex:function:MyApp::VisMod::entry/1".to_owned(),
        "calls".to_owned(),
        "MyApp::VisMod::secret/1".to_owned(),
        true
    )));
    assert!(!v_priv.contains(&(
        "sym:lib/my_app/vis_caller.ex:function:MyApp::VisCaller::via_remote/1".to_owned(),
        "calls".to_owned(),
        "MyApp::VisMod::secret/1".to_owned(),
        true
    )));
    assert!(!v_priv.contains(&(
        "sym:lib/my_app/vis_caller.ex:function:MyApp::VisCaller::via_import/1".to_owned(),
        "calls".to_owned(),
        "MyApp::VisMod::secret/1".to_owned(),
        true
    )));
    assert_eq!(v_priv, fresh_vis("priv"));

    write(&repo, "lib/my_app/vis_mod.ex", secret_pub);
    sync_repository(&repo, &db, &registry).expect("sync vis public");
    let v_pub = vis_sig(&db);
    assert!(v_pub.contains(&(
        "sym:lib/my_app/vis_caller.ex:function:MyApp::VisCaller::via_remote/1".to_owned(),
        "calls".to_owned(),
        "MyApp::VisMod::secret/1".to_owned(),
        true
    )));
    assert!(v_pub.contains(&(
        "sym:lib/my_app/vis_caller.ex:function:MyApp::VisCaller::via_import/1".to_owned(),
        "calls".to_owned(),
        "MyApp::VisMod::secret/1".to_owned(),
        true
    )));
    assert_eq!(v_pub, fresh_vis("pub"));

    write(&repo, "lib/my_app/vis_mod.ex", secret_priv);
    sync_repository(&repo, &db, &registry).expect("sync vis private again");
    assert_eq!(vis_sig(&db), v_priv);
    assert_eq!(vis_sig(&db), fresh_vis("priv_back"));

    // Competing definition added/removed in another file must rebind an unchanged caller's
    // resolved `calls` edge to/from `possible_calls` (Ambiguous), matching a fresh sync.
    write(
        &repo,
        "lib/my_app/dup_one.ex",
        r#"defmodule MyApp.DupMod do
  def work(x), do: x
end
"#,
    );
    write(
        &repo,
        "lib/my_app/dup_caller.ex",
        r#"defmodule MyApp.DupCaller do
  alias MyApp.DupMod
  def run(x), do: DupMod.work(x)
end
"#,
    );
    let dup_sig = |db_path: &std::path::Path| -> Vec<(String, String)> {
        let q = CodeGraphQuery::open(db_path).expect("open query for dup_sig");
        let ctx = q
            .context(
                "sym:lib/my_app/dup_caller.ex:function:MyApp::DupCaller::run/1",
                false,
                false,
            )
            .expect("dup_caller context");
        let mut sigs: Vec<(String, String)> = ctx
            .outgoing
            .into_iter()
            .filter(|e| e.relation_type == "calls" || e.relation_type == "possible_calls")
            .map(|e| (e.relation_type, e.peer_id))
            .collect();
        sigs.sort();
        sigs
    };
    let fresh_dup = |tag: &str| -> Vec<(String, String)> {
        let p = dir.join(format!("fresh_dup_{tag}.db"));
        sync_repository(&repo, &p, &registry).expect("fresh dup sync");
        let sig = dup_sig(&p);
        let _ = fs::remove_file(&p);
        sig
    };

    sync_repository(&repo, &db, &registry).expect("sync dup unique");
    let dup_unique = dup_sig(&db);
    assert_eq!(dup_unique.len(), 1);
    assert_eq!(dup_unique[0].0, "calls");
    assert_eq!(dup_unique, fresh_dup("unique"));

    write(
        &repo,
        "lib/my_app/dup_two.ex",
        r#"defmodule MyApp.DupMod do
  def work(x), do: x
end
"#,
    );
    sync_repository(&repo, &db, &registry).expect("sync dup competing");
    let dup_amb = dup_sig(&db);
    assert_eq!(dup_amb.len(), 2, "expected 2 possible_calls: {dup_amb:?}");
    assert!(dup_amb.iter().all(|(rel, _)| rel == "possible_calls"));
    assert_eq!(dup_amb, fresh_dup("amb"));

    fs::remove_file(repo.join("lib/my_app/dup_two.ex")).expect("remove dup_two.ex");
    sync_repository(&repo, &db, &registry).expect("sync dup resolved again");
    assert_eq!(dup_sig(&db), dup_unique);
    assert_eq!(dup_sig(&db), fresh_dup("restored"));

    let _ = fs::remove_dir_all(dir);
}

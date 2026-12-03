import { test } from "node:test";
import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { appendFileSync, chmodSync, copyFileSync, existsSync, mkdtempSync, mkdirSync, readFileSync, realpathSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const source = join(dirname(fileURLToPath(import.meta.url)), "guard-git");
const root = realpathSync(mkdtempSync(join(tmpdir(), "guard-git-")));
const shared = join(root, "shared");
const worktree = join(root, "worktree");
const clone = join(root, "clone");
const linked = join(root, "linked-guard");

function git(directory, ...args) {
  execFileSync("git", ["-C", directory, ...args], { stdio: "ignore" });
}

mkdirSync(join(shared, "scripts", "agent"), { recursive: true });
mkdirSync(join(shared, "apps"));
copyFileSync(source, join(shared, "scripts", "agent", "guard-git"));
git(shared, "init", "-q", "-b", "work");
git(shared, "add", "scripts");
git(shared, "-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgSign=false", "-c", "tag.gpgSign=false", "commit", "-q", "-m", "init");
git(shared, "worktree", "add", "-q", "-b", "feature", worktree);
git(root, "clone", "-q", shared, clone);
symlinkSync(join(shared, "scripts", "agent", "guard-git"), linked);

test.after(() => rmSync(root, { recursive: true, force: true }));

const guardOf = (checkout) => join(checkout, "scripts", "agent", "guard-git");

function verdict(command, cwd = shared, { guard = guardOf(shared), project = shared, extraEnv = {} } = {}) {
  const env = { ...process.env, ...extraEnv };
  if (!("ARDIA_SKIP_PUSH_CHECKS" in extraEnv)) delete env.ARDIA_SKIP_PUSH_CHECKS;
  if (!("ARDIA_GUARD_COMMON_DIR" in extraEnv)) delete env.ARDIA_GUARD_COMMON_DIR;
  if (project === null) delete env.CLAUDE_PROJECT_DIR;
  else env.CLAUDE_PROJECT_DIR = project;
  const result = spawnSync("python3", [guard], { input: JSON.stringify({ tool_input: { command }, cwd }), encoding: "utf8", env });
  return result.status === 2 ? "blocked" : result.status === 0 ? "allowed" : `status ${result.status}: ${result.stderr}`;
}

test("destructive commands stay blocked in the shared checkout and its subfolders", () => {
  for (const command of [
    "git checkout -- README.md",
    "git switch main",
    "git restore README.md",
    "git stash",
    "git reset --hard HEAD",
    "git clean -fd",
    "echo hi && git switch main",
  ]) {
    assert.equal(verdict(command), "blocked", command);
    assert.equal(verdict(command, join(shared, "apps")), "blocked", command);
  }
});

test("safe forms pass in the shared checkout", () => {
  for (const command of ["git checkout -b topic", "git restore --staged README.md", "git status", "git show HEAD:README.md"]) {
    assert.equal(verdict(command), "allowed", command);
  }
});

test("a linked worktree and a separate clone may switch, reset, stash and clean", () => {
  for (const command of ["git switch main", "git checkout -- a.txt", "git reset --hard HEAD", "git stash", "git clean -fd", "git restore a.txt"]) {
    assert.equal(verdict(command, worktree), "allowed", `worktree: ${command}`);
    assert.equal(verdict(command, clone), "allowed", `clone: ${command}`);
  }
});

test("the directory a command moves to decides, by cd or git -C", () => {
  assert.equal(verdict(`cd ${worktree} && git switch main`), "allowed");
  assert.equal(verdict(`cd "${clone}" && git reset --hard HEAD`), "allowed");
  assert.equal(verdict(`git -C ${worktree} switch main`), "allowed");
  assert.equal(verdict(`git -C ${shared} switch main`, worktree), "blocked");
  assert.equal(verdict(`cd ${shared} && git stash`, clone), "blocked");
  assert.equal(verdict(`cd ${worktree} && cd ../shared && git clean -fd`, clone), "blocked");
  assert.equal(verdict(`cd ${worktree} && git switch main; cd ${shared} && git stash`), "blocked");
});

test("relative paths resolve from where the command already is", () => {
  assert.equal(verdict("cd ../shared/apps && git stash", worktree), "blocked");
  assert.equal(verdict("cd ../worktree && git switch main", shared), "allowed");
  assert.equal(verdict("git -C ../clone reset --hard HEAD", shared), "allowed");
  assert.equal(verdict("cd apps && cd .. && git stash", shared), "blocked");
  assert.equal(verdict("cd .. && cd shared && git clean -fd", clone), "blocked");
});

test("a subshell's cd ends with the subshell", () => {
  assert.equal(verdict(`(cd ${worktree} && git switch main)`), "allowed");
  assert.equal(verdict(`(cd ${worktree}); git switch main`), "blocked");
  assert.equal(verdict(`echo $(cd ${worktree}) && git stash`), "blocked");
  assert.equal(verdict(`cd ${worktree} && (cd ${shared}) && git stash`), "allowed");
  assert.equal(verdict(`(cd ${worktree} && echo ")" && git switch main)`), "allowed");
  assert.equal(verdict(`cd ${worktree} && (cd ${shared} && git stash)`), "blocked");
});

test("pushd, popd and cd - follow the directory stack", () => {
  assert.equal(verdict(`pushd ${worktree} && git switch main`), "allowed");
  assert.equal(verdict(`pushd ${worktree} && popd && git switch main`), "blocked");
  assert.equal(verdict(`cd ${worktree} && pushd ${shared} && popd && git stash`), "allowed");
  assert.equal(verdict(`pushd ${worktree} && pushd ${clone} && pushd && git stash`), "allowed");
  assert.equal(verdict(`pushd ${worktree} >/dev/null; popd >/dev/null; git clean -fd`), "blocked");
  assert.equal(verdict(`cd ${worktree} && cd - && git stash`), "blocked");
  assert.equal(verdict(`cd ${shared} && cd - && git stash`, clone), "allowed");
});

test("quoted text that only shows a git command is not a git command", () => {
  for (const command of [
    'echo "git checkout -- x"',
    "echo 'git switch main'",
    'printf "%s\\n" "run git stash, then git reset --hard"',
    'gh pr comment 1 --body "please git clean -fd first"',
    "git log --grep='git reset --hard'",
    'git commit -m "undo with git checkout -- file"',
  ]) {
    assert.equal(verdict(command), "allowed", command);
  }
});

test("command substitutions are commands, quoted or not", () => {
  assert.equal(verdict('echo "$(git stash)"'), "blocked");
  assert.equal(verdict("x=$(git switch main)"), "blocked");
  assert.equal(verdict("echo `git clean -fd`"), "blocked");
  assert.equal(verdict('echo "`git reset --hard`"'), "blocked");
  assert.equal(verdict(`echo "$(cd ${worktree} && git switch main)"`), "allowed");
  assert.equal(verdict(`cd ${worktree} && echo "$(git stash)"`), "allowed");
  assert.equal(verdict(`echo "$(cd ${worktree})" && git stash`), "blocked");
});

test("a cd that may fail keeps the old directory in play", () => {
  assert.equal(verdict(`cd ${worktree}; git switch main`), "blocked");
  assert.equal(verdict(`cd ${worktree}\ngit switch main`), "blocked");
  assert.equal(verdict(`cd ${worktree} || git stash`), "blocked");
  assert.equal(verdict(`cd ${worktree} && git switch main`), "allowed");
  assert.equal(verdict(`cd ${shared}; git stash`, clone), "blocked");
  assert.equal(verdict(`cd ${root}/missing; git stash`, clone), "allowed");
  assert.equal(verdict(`cd ${worktree} | cat && git stash`), "blocked");
  assert.equal(verdict(`cd ${worktree} || exit 1; git switch main`), "allowed");
  assert.equal(verdict(`cd ${worktree} || return; git switch main`), "allowed");
  assert.equal(verdict(`cd ${worktree} || echo failed; git switch main`), "blocked");
  assert.equal(verdict(`cd ${clone} || git stash`, worktree), "allowed");
  assert.equal(verdict(`pushd ${worktree}; git stash`), "blocked");
});

test("an && chain that stops early falls through to the next list in the old directory", () => {
  const missing = join(root, "missing-directory");
  assert.equal(verdict(`cd ${missing} && true; git stash`), "blocked");
  assert.equal(verdict(`cd ${worktree} && true; git stash`), "blocked");
  assert.equal(verdict(`cd ${worktree} && echo moved && git stash`), "allowed");
  assert.equal(verdict(`cd ${worktree} && git stash`), "allowed");
  assert.equal(verdict(`cd ${worktree} || exit 1; git stash`), "allowed");
  assert.equal(verdict(`cd ${worktree} && true || exit 1; git stash`), "allowed");
  assert.equal(verdict(`cd ${missing} && cd ${worktree}; git stash`), "blocked");
  assert.equal(verdict(`cd ${worktree} && false; git stash`), "blocked");
  assert.equal(verdict(`cd ${worktree} && { echo hi; } && git stash`), "allowed");
  assert.equal(verdict(`cd ${worktree} && git show --stat x | head -3 && git stash`), "allowed");
  assert.equal(verdict(`cd ${missing} && git show --stat x | head -3 && git stash`, worktree), "allowed");
  assert.equal(verdict(`cd ${worktree} && git log | head -1; git stash`), "blocked");
});

test("a subshell's exit never moves the outer shell", () => {
  assert.equal(verdict(`(cd ${worktree} || exit 1); git stash`), "blocked");
  assert.equal(verdict(`(cd ${worktree} || exit 1); git stash`, worktree), "allowed");
  assert.equal(verdict(`(cd ${worktree} || exit 1) && git stash`, clone), "allowed");
  assert.equal(verdict(`cd ${worktree} || exit 1; (git stash)`), "allowed");
  assert.equal(verdict("exit 1 | cat; git stash"), "blocked");
  assert.equal(verdict("cat | exit 1; git stash"), "blocked");
  assert.equal(verdict("exit 1 & git stash"), "blocked");
  assert.equal(verdict(`cd ${worktree} || exit 1 & git stash`), "blocked");
  assert.equal(verdict(`cat | cd ${worktree} && git stash`), "blocked");
});

test("a fresh clone made in the same command may switch at once", () => {
  const fresh = join(root, "fresh");
  assert.equal(verdict(`git clone --depth 1 x ${fresh} && cd ${fresh} && git switch -c topic`), "allowed");
});

test("text that only mentions a command is judged by where it would run", () => {
  assert.equal(verdict(`cd ${clone} && python3 - <<'EOF'\nprint("git checkout -- <file>")\nEOF`), "allowed");
  assert.equal(verdict(`python3 - <<'EOF'\nprint("x")\ngit checkout -- file\nEOF`), "blocked");
});

test("the shared checkout is the one the guard lives in, whatever CLAUDE_PROJECT_DIR says", () => {
  assert.equal(verdict("git switch main", shared, { project: null }), "blocked");
  assert.equal(verdict("git switch main", root, { project: null }), "allowed");
  assert.equal(verdict(`cd ${shared} && git stash`, root, { project: null }), "blocked");
  assert.equal(verdict("git switch main", shared, { project: clone }), "blocked");
  assert.equal(verdict("git switch main", clone, { project: clone }), "allowed");
  assert.equal(verdict("git switch main", worktree, { project: root }), "allowed");
  assert.equal(verdict("git switch main", shared, { guard: linked, project: null }), "blocked");
  assert.equal(verdict("git switch main", worktree, { guard: linked, project: null }), "allowed");
});

test("a session started in a worktree still guards the shared checkout and frees its own", () => {
  assert.equal(verdict("git switch main", worktree, { guard: guardOf(worktree), project: worktree }), "allowed");
  assert.equal(verdict("git switch main", shared, { guard: guardOf(worktree), project: worktree }), "blocked");
});

test("outside any repository nothing is blocked", () => {
  assert.equal(verdict("git stash", root), "allowed");
});

const agentDir = dirname(source);
const checksScript = join(agentDir, "..", "gpui-checks.sh");
const launcherSource = join(agentDir, "guard-launch");
const fakeBin = join(root, "bin");
const author = ["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgSign=false", "-c", "tag.gpgSign=false"];
let fixtures = 0;

mkdirSync(fakeBin, { recursive: true });
writeFileSync(join(fakeBin, "cargo"), '#!/bin/sh\necho "cargo $*" >> "${FAKE_CARGO_LOG:-/dev/null}"\n[ -z "$FAKE_CARGO_FAILS" ]\n');
chmodSync(join(fakeBin, "cargo"), 0o755);

function quietEnv(extra = {}) {
  const env = { ...process.env, ...extra };
  for (const name of ["ARDIA_SKIP_PUSH_CHECKS", "ARDIA_GUARD_COMMON_DIR", "GIT_DIR", "GIT_INDEX_FILE", "GIT_WORK_TREE", "CI"]) {
    if (!(name in extra)) delete env[name];
  }
  return env;
}

function rustGit(directory, ...args) {
  return execFileSync("git", ["-C", directory, ...author, ...args], {
    encoding: "utf8",
    stdio: ["ignore", "pipe", "ignore"],
    env: quietEnv(),
  }).trim();
}

function gitResult(directory, args, extra = {}) {
  return spawnSync("git", ["-C", directory, ...author, ...args], { encoding: "utf8", env: quietEnv(extra) });
}

function write(directory, path, text) {
  mkdirSync(dirname(join(directory, path)), { recursive: true });
  writeFileSync(join(directory, path), text);
}

function commitFile(directory, path, text) {
  mkdirSync(dirname(join(directory, path)), { recursive: true });
  appendFileSync(join(directory, path), text);
  rustGit(directory, "add", path);
  rustGit(directory, "commit", "-q", "-m", path);
}

function rustFixture() {
  const base = join(root, `rust-${++fixtures}`);
  const tree = join(base, "tree");
  const origin = join(base, "origin.git");
  mkdirSync(join(tree, "scripts", "agent"), { recursive: true });
  copyFileSync(checksScript, join(tree, "scripts", "gpui-checks.sh"));
  mkdirSync(join(tree, "scripts", "lib"), { recursive: true });
  copyFileSync(join(agentDir, "..", "lib", "current-copy.sh"), join(tree, "scripts", "lib", "current-copy.sh"));
  copyFileSync(source, join(tree, "scripts", "agent", "guard-git"));
  copyFileSync(launcherSource, join(tree, "scripts", "agent", "guard-launch"));
  copyFileSync(join(dirname(source), "deadline"), join(tree, "scripts", "agent", "deadline"));
  chmodSync(join(tree, "scripts", "agent", "guard-launch"), 0o755);
  write(tree, "Cargo.toml", "[workspace]\n");
  for (const crate of ["ardia-ui", "ardia-state"]) {
    write(tree, `crates/${crate}/Cargo.toml`, "[package]\n");
    write(tree, `crates/${crate}/src/lib.rs`, `pub fn ${crate.replace("-", "_")}() {}\n`);
  }
  write(tree, "README.md", "hi\n");
  execFileSync("git", ["init", "-q", "--bare", "-b", "main", origin], { env: quietEnv() });
  rustGit(tree, "init", "-q", "-b", "main");
  rustGit(tree, "add", ".");
  rustGit(tree, "commit", "-q", "-m", "init");
  rustGit(tree, "remote", "add", "origin", origin);
  rustGit(tree, "push", "-q", "-u", "origin", "main");
  rustGit(tree, "switch", "-q", "-c", "topic");
  return { base, tree, origin, other: join(base, "other") };
}

function checks(directory, args, { failing = false, log } = {}) {
  const extra = { PATH: `${fakeBin}:${process.env.PATH}`, GPUI_CHECKS_HERE: "1" };
  if (failing) extra.FAKE_CARGO_FAILS = "1";
  if (log) extra.FAKE_CARGO_LOG = log;
  return spawnSync(join(directory, "scripts", "gpui-checks.sh"), args, { cwd: directory, encoding: "utf8", env: quietEnv(extra) });
}

function passingChecks(directory, args = ["--touched", "fmt", "clippy", "test"]) {
  const result = checks(directory, args);
  assert.equal(result.status, 0, result.stderr);
  return result;
}

const markerOf = (directory) => join(rustGit(directory, "rev-parse", "--path-format=absolute", "--git-dir"), "gpui-checks-ok");
const push = (directory, command = "git push", options = {}) => verdict(command, directory, options);

function blockMessage(directory, command = "git push") {
  return spawnSync("python3", [guardOf(shared)], {
    input: JSON.stringify({ tool_input: { command }, cwd: directory }),
    encoding: "utf8",
    env: quietEnv(),
  }).stderr;
}

function mainMovesOn(fixture, label) {
  if (!existsSync(fixture.other)) execFileSync("git", ["clone", "-q", fixture.origin, fixture.other], { env: quietEnv() });
  rustGit(fixture.other, "pull", "-q", "--ff-only");
  commitFile(fixture.other, "third_party/gpui/src/lib.rs", `pub fn ${label}() {}\n`);
  commitFile(fixture.other, "Cargo.lock", `# ${label}\n`);
  commitFile(fixture.other, "crates/ardia-state/src/lib.rs", `pub fn ${label}_state() {}\n`);
  rustGit(fixture.other, "push", "-q", "origin", "HEAD:main");
  rustGit(fixture.tree, "fetch", "-q", "origin");
}

test("a push that carries no Rust change needs no checks", () => {
  const { tree } = rustFixture();
  commitFile(tree, "docs/notes.md", "notes\n");
  assert.equal(existsSync(markerOf(tree)), false);
  for (const command of ["git push", "git push -u origin topic", "git push origin HEAD:refs/heads/topic"]) {
    assert.equal(push(tree, command), "allowed", command);
  }
});

test("a Rust push without a recorded checks run is blocked in every push form", () => {
  const { tree } = rustFixture();
  commitFile(tree, "crates/ardia-ui/src/lib.rs", "pub fn more() {}\n");
  for (const command of [
    "git push",
    "git push -u origin topic",
    "git push origin HEAD:main",
    "git push --force-with-lease origin HEAD:refs/heads/topic",
    "git push origin +topic",
    `git -C ${tree} push origin topic`,
    `cd ${tree} && git push`,
    "git status && git push",
  ]) {
    assert.equal(push(tree, command), "blocked", command);
  }
  for (const command of ["git push --dry-run", "git push origin --delete topic", "git push --tags", "git push origin :topic"]) {
    assert.equal(push(tree, command), "allowed", command);
  }
});

test("touched Clippy scopes the pre-push check while workspace Clippy covers all crates", () => {
  const { tree } = rustFixture();
  commitFile(tree, "crates/ardia-ui/src/lib.rs", "pub fn more() {}\n");
  const log = join(tree, "cargo.log");
  assert.equal(checks(tree, ["--touched", "clippy"], { log }).status, 0);
  assert.match(readFileSync(log, "utf8"), /^cargo clippy --locked --no-deps -p ardia-ui --all-targets --/m);
  assert.equal(checks(tree, ["clippy"], { log }).status, 0);
  assert.match(readFileSync(log, "utf8"), /cargo clippy .* -p ardia-state .* -p ardia-ui /);
});

test("the block names the command to run", () => {
  const { tree } = rustFixture();
  commitFile(tree, "crates/ardia-ui/src/lib.rs", "pub fn more() {}\n");
  const message = blockMessage(tree);
  assert.match(message, /merge base with origin\/main/);
  assert.match(message, /scripts\/gpui-checks\.sh --touched fmt clippy test/);
  assert.match(message, /cargo clippy --locked --no-deps -p ardia-ui --all-targets -- -D warnings/);
  assert.match(message, /scripts\/gpui-checks\.sh --record/);
  assert.doesNotMatch(message, /predates the push record/);
});

test("a checkout whose gpui-checks.sh predates the record is told to update first", () => {
  const { tree } = rustFixture();
  writeFileSync(join(tree, "scripts", "gpui-checks.sh"), "#!/bin/sh\nexit 64\n");
  commitFile(tree, "crates/ardia-ui/src/lib.rs", "pub fn more() {}\n");
  assert.equal(push(tree), "blocked");
  assert.match(blockMessage(tree), /predates the push record: merge or rebase origin\/main first/);
});

test("a passing run of fmt, clippy and the touched crates' tests lets the push through", () => {
  const { base, tree } = rustFixture();
  commitFile(tree, "crates/ardia-ui/src/lib.rs", "pub fn more() {}\n");
  const log = join(base, "cargo.log");
  const result = checks(tree, ["--touched", "fmt", "clippy", "test"], { log });
  assert.equal(result.status, 0, result.stderr);
  const ran = readFileSync(log, "utf8");
  assert.match(ran, /cargo test --locked --no-run -p ardia-ui\n/);
  for (const selection of ["--lib race_lab::", "--lib -- --skip race_lab::", "--bins", "--doc"]) {
    assert.match(ran, new RegExp(`cargo test --locked --no-fail-fast -p ardia-ui ${selection}\\n`), `the touched crate's ${selection} tests run`);
  }
  assert.match(readFileSync(markerOf(tree), "utf8"), /^tested ardia-ui$/m);
  for (const command of ["git push", "git push -u origin topic", "git push origin HEAD:main", `cd ${tree} && git push`]) {
    assert.equal(push(tree, command), "allowed", command);
  }
});

test("a commit that changes no Rust keeps the recorded run valid", () => {
  const { tree } = rustFixture();
  commitFile(tree, "crates/ardia-ui/src/lib.rs", "pub fn more() {}\n");
  passingChecks(tree);
  commitFile(tree, "docs/notes.md", "more notes\n");
  assert.equal(push(tree), "allowed");
});

test("a new Rust commit after the run blocks the push again", () => {
  const { tree } = rustFixture();
  commitFile(tree, "crates/ardia-ui/src/lib.rs", "pub fn more() {}\n");
  passingChecks(tree);
  commitFile(tree, "crates/ardia-ui/src/lib.rs", "pub fn again() {}\n");
  assert.equal(push(tree), "blocked");
  passingChecks(tree);
  assert.equal(push(tree), "allowed");
});

test("a run that skipped the tests of a touched crate does not count", () => {
  const { tree } = rustFixture();
  commitFile(tree, "crates/ardia-ui/src/lib.rs", "pub fn more() {}\n");
  commitFile(tree, "crates/ardia-state/src/lib.rs", "pub fn other() {}\n");
  passingChecks(tree, ["fmt", "clippy"]);
  assert.match(readFileSync(markerOf(tree), "utf8"), /^tested $/m);
  assert.equal(push(tree), "blocked");
  passingChecks(tree, ["--crates", "ardia-state", "fmt", "clippy", "test"]);
  assert.equal(push(tree), "blocked");
  passingChecks(tree, ["--crates", "ardia-state,ardia-ui", "fmt", "clippy", "test"]);
  assert.equal(push(tree), "allowed");
});

test("a workspace manifest change needs every crate's tests", () => {
  const { tree } = rustFixture();
  commitFile(tree, "Cargo.lock", "# lock\n");
  passingChecks(tree, ["--crates", "ardia-ui,ardia-state", "fmt", "clippy", "test"]);
  assert.equal(push(tree), "blocked");
  passingChecks(tree);
  assert.match(readFileSync(markerOf(tree), "utf8"), /^tested all$/m);
  assert.equal(push(tree), "allowed");
});

test("a manifest change among thousands of crate changes still asks for every crate's tests", () => {
  const { tree } = rustFixture();
  for (let index = 0; index < 3000; index += 1) {
    write(tree, `crates/ardia-ui/src/generated_${index}.rs`, `pub fn generated_${index}() {}\n`);
  }
  write(tree, "Cargo.lock", "# lock\n");
  rustGit(tree, "add", "-A");
  rustGit(tree, "commit", "-q", "-m", "many");
  const result = passingChecks(tree);
  assert.match(result.stdout, /touched crates: all/);
  assert.match(readFileSync(markerOf(tree), "utf8"), /^tested all$/m);
  assert.equal(push(tree), "allowed");
});

test("a failing run removes the record", () => {
  const { tree } = rustFixture();
  commitFile(tree, "crates/ardia-ui/src/lib.rs", "pub fn more() {}\n");
  passingChecks(tree);
  assert.notEqual(checks(tree, ["--touched", "fmt", "clippy", "test"], { failing: true }).status, 0);
  assert.equal(existsSync(markerOf(tree)), false);
  assert.equal(push(tree), "blocked");
});

test("checks on uncommitted edits count once the same edits are committed", () => {
  const { tree } = rustFixture();
  appendFileSync(join(tree, "crates", "ardia-ui", "src", "lib.rs"), "pub fn pending() {}\n");
  passingChecks(tree);
  rustGit(tree, "commit", "-q", "-am", "pending");
  assert.equal(push(tree), "allowed");
  appendFileSync(join(tree, "crates", "ardia-ui", "src", "lib.rs"), "pub fn drift() {}\n");
  rustGit(tree, "commit", "-q", "-am", "drift");
  assert.equal(push(tree), "blocked");
});

test("an edit of the same size in the same clock tick as the index write is still seen", () => {
  const { tree } = rustFixture();
  const file = join(tree, "crates", "ardia-ui", "src", "lib.rs");
  writeFileSync(file, "pub fn aaaa() {}\n");
  rustGit(tree, "commit", "-q", "-am", "first");
  writeFileSync(file, "pub fn bbbb() {}\n");
  passingChecks(tree);
  rustGit(tree, "commit", "-q", "-am", "second");
  assert.equal(push(tree), "allowed");
});

test("--record runs fmt and the touched crates' tests after a per-crate clippy", () => {
  const { base, tree } = rustFixture();
  commitFile(tree, "crates/ardia-ui/src/lib.rs", "pub fn more() {}\n");
  const log = join(base, "record.log");
  const result = checks(tree, ["--record"], { log });
  assert.equal(result.status, 0, result.stderr);
  const ran = readFileSync(log, "utf8");
  assert.match(ran, /cargo fmt --check/);
  assert.match(ran, /cargo test --locked --no-run -p ardia-ui\n/);
  for (const selection of ["--lib race_lab::", "--lib -- --skip race_lab::", "--bins", "--doc"]) {
    assert.match(ran, new RegExp(`cargo test --locked --no-fail-fast -p ardia-ui ${selection}\\n`), `the touched crate's ${selection} tests run`);
  }
  assert.doesNotMatch(ran, /cargo clippy/);
  assert.equal(push(tree), "allowed", blockMessage(tree));
});

test("a worktree keeps its own record", () => {
  const { base, tree } = rustFixture();
  const side = join(base, "side");
  commitFile(tree, "crates/ardia-ui/src/lib.rs", "pub fn more() {}\n");
  passingChecks(tree);
  rustGit(tree, "worktree", "add", "-q", "-b", "side", side, "origin/main");
  commitFile(side, "crates/ardia-state/src/lib.rs", "pub fn side() {}\n");
  assert.equal(push(side, "git push -u origin side"), "blocked");
  assert.equal(push(tree, `cd ${side} && git push origin HEAD:refs/heads/side`), "blocked");
  passingChecks(side);
  assert.equal(push(side, "git push -u origin side"), "allowed");
  assert.equal(push(tree, `cd ${side} && git push origin HEAD:refs/heads/side`), "allowed");
  assert.equal(push(tree), "allowed");
});

test("only the session environment skips the checks, and the skip is logged", () => {
  const { tree } = rustFixture();
  commitFile(tree, "crates/ardia-ui/src/lib.rs", "pub fn skipped() {}\n");
  assert.equal(push(tree, "ARDIA_SKIP_PUSH_CHECKS=1 git push"), "blocked");
  assert.equal(push(tree, "git push", { extraEnv: { ARDIA_SKIP_PUSH_CHECKS: "1" } }), "allowed");
  const log = join(rustGit(tree, "rev-parse", "--path-format=absolute", "--git-common-dir"), "ardia-skipped-push-checks.log");
  assert.match(readFileSync(log, "utf8"), /\tgit push\n$/);
});

test("merging origin/main keeps the record: main's Rust changes are CI's, not the pusher's", () => {
  const fixture = rustFixture();
  const { tree } = fixture;
  commitFile(tree, "crates/ardia-ui/src/lib.rs", "pub fn merged_branch() {}\n");
  passingChecks(tree);
  assert.match(readFileSync(markerOf(tree), "utf8"), /^tested ardia-ui$/m);
  mainMovesOn(fixture, "merged_main");
  rustGit(tree, "merge", "-q", "--no-edit", "origin/main");
  assert.equal(push(tree, "git push -u origin topic"), "allowed");
  assert.equal(push(tree, "git push origin HEAD:main"), "allowed");
});

test("a branch pushed before main moved is judged against main, not its own remote tip", () => {
  const fixture = rustFixture();
  const { tree } = fixture;
  commitFile(tree, "crates/ardia-ui/src/lib.rs", "pub fn pushed_early() {}\n");
  passingChecks(tree);
  rustGit(tree, "push", "-q", "-u", "origin", "topic");
  mainMovesOn(fixture, "after_push");
  rustGit(tree, "merge", "-q", "--no-edit", "origin/main");
  assert.equal(push(tree), "allowed");
  commitFile(tree, "crates/ardia-ui/src/lib.rs", "pub fn own_follow_up() {}\n");
  assert.equal(push(tree), "blocked");
  const message = blockMessage(tree);
  assert.match(message, /\(crates\/ardia-ui\/src\/lib\.rs\)/);
  assert.doesNotMatch(message, /third_party|Cargo\.lock|ardia-state/);
});

test("rebasing on origin/main keeps the record", () => {
  const fixture = rustFixture();
  const { tree } = fixture;
  commitFile(tree, "crates/ardia-ui/src/lib.rs", "pub fn rebased_branch() {}\n");
  passingChecks(tree);
  mainMovesOn(fixture, "rebased_main");
  rustGit(tree, "rebase", "-q", "origin/main");
  assert.equal(push(tree, "git push -u origin topic"), "allowed");
});

test("a merge that changes the pusher's own Rust file needs a new run", () => {
  const fixture = rustFixture();
  const { tree } = fixture;
  commitFile(tree, "crates/ardia-state/src/lib.rs", "pub fn overlap_branch() {}\n");
  passingChecks(tree);
  mainMovesOn(fixture, "overlap_main");
  assert.throws(() => rustGit(tree, "merge", "-q", "--no-edit", "origin/main"));
  writeFileSync(join(tree, "crates", "ardia-state", "src", "lib.rs"), "pub fn resolved() {}\n");
  rustGit(tree, "add", "-A");
  rustGit(tree, "commit", "-q", "--no-edit");
  assert.equal(rustGit(tree, "rev-list", "--count", "--merges", "-1", "HEAD"), "1");
  assert.equal(push(tree), "blocked");
  assert.match(blockMessage(tree), /\(crates\/ardia-state\/src\/lib\.rs\)/);
});

test("an edit that was checked but is not pushed does not count", () => {
  const { tree } = rustFixture();
  commitFile(tree, "crates/ardia-ui/src/lib.rs", "pub fn pushed_part() {}\n");
  appendFileSync(join(tree, "crates", "ardia-state", "src", "lib.rs"), "pub fn unpushed_part() {}\n");
  passingChecks(tree);
  rustGit(tree, "checkout", "--", "crates/ardia-state/src/lib.rs");
  assert.equal(push(tree), "blocked");
  assert.match(blockMessage(tree), /different set of Rust changes/);
});

test("a record from before change sets is ignored", () => {
  const { tree } = rustFixture();
  commitFile(tree, "crates/ardia-ui/src/lib.rs", "pub fn more() {}\n");
  passingChecks(tree);
  assert.equal(push(tree), "allowed");
  writeFileSync(markerOf(tree), readFileSync(markerOf(tree), "utf8").replace(/^base .*\n/m, ""));
  assert.equal(push(tree), "blocked");
});

const ciRecordOf = (directory) => join(rustGit(directory, "rev-parse", "--path-format=absolute", "--git-dir"), "gpui-checks-ci");
const fakeGhBin = join(root, "gh-bin");
mkdirSync(fakeGhBin, { recursive: true });
writeFileSync(
  join(fakeGhBin, "gh"),
  [
    "#!/bin/sh",
    'echo "$*" >> "$FAKE_GH_DIR/calls.log"',
    'if [ "$1 $2" = "api graphql" ]; then',
    '  [ -n "${FAKE_GH_DOWN:-}${FAKE_GH_GRAPHQL_DOWN:-}" ] && { echo "Post \\"https://api.github.com/graphql\\": dial tcp: i/o timeout" >&2; exit 1; }',
    '  if [ -n "${FAKE_GH_FLAKY:-}" ] && [ ! -f "$FAKE_GH_DIR/flaked" ]; then touch "$FAKE_GH_DIR/flaked"; echo "HTTP 502: Bad Gateway (https://api.github.com/graphql)" >&2; exit 1; fi',
    '  [ -n "${FAKE_GH_GRAPHQL_LIMIT:-}" ] && { echo "gh: API rate limit already exceeded for user ID 1." >&2; exit 1; }',
    '  [ -n "${FAKE_GH_GRAPHQL:-}" ] && { cat "$FAKE_GH_DIR/graphql.json"; exit 0; }',
    "  exit 1",
    "fi",
    '[ -n "${FAKE_GH_DOWN:-}" ] && { echo \'{"message":"Bad Gateway"}\'; echo "HTTP 502: Bad Gateway (https://api.github.com/repos/x/y)" >&2; exit 1; }',
    '[ -n "${FAKE_GH_REST_LIMIT:-}" ] && { echo \'{"message":"API rate limit exceeded for user ID 1."}\'; echo "gh: API rate limit exceeded (HTTP 403)" >&2; exit 1; }',
    'case "$2" in */actions/runs/*) run="${2##*/actions/runs/}"; [ -f "$FAKE_GH_DIR/$run.json" ] && cat "$FAKE_GH_DIR/$run.json" && exit 0 ;; esac',
    "exit 1",
    "",
  ].join("\n"),
);
chmodSync(join(fakeGhBin, "gh"), 0o755);

let ciRuns = 4200;

function ciRun(fixture, sha, { conclusion = "success", path = ".github/workflows/agent-check.yml", steps = "fmt clippy test", branch = "main", crates = "all" } = {}) {
  const id = String(++ciRuns);
  const dir = join(fixture.base, "gh");
  mkdirSync(dir, { recursive: true });
  const title = `agent-check ${sha} slottest-1-2: scripts/gpui-checks.sh --crates ${crates} ${steps}`;
  writeFileSync(join(dir, `${id}.json`), JSON.stringify({ id: Number(id), path, event: "workflow_dispatch", conclusion, head_branch: branch, display_title: title }));
  const graphql = existsSync(join(dir, "graphql.json")) ? JSON.parse(readFileSync(join(dir, "graphql.json"), "utf8")) : { data: {} };
  graphql.data[`r${id}`] = {
    databaseId: Number(id),
    event: "workflow_dispatch",
    displayTitle: title,
    file: { path },
    checkSuite: { conclusion: conclusion.toUpperCase(), branch: { name: branch } },
  };
  writeFileSync(join(dir, "graphql.json"), JSON.stringify(graphql));
  writeFileSync(ciRecordOf(fixture.tree), `run ${id}\n`);
  return id;
}

const ghEnv = (fixture, extra = {}) => ({ PATH: `${fakeGhBin}:${process.env.PATH}`, FAKE_GH_DIR: join(fixture.base, "gh"), AC_CI_CACHE: join(fixture.base, "ci-cache"), ...extra });
const pushWithGh = (fixture, extra = {}) => push(fixture.tree, "git push", { extraEnv: ghEnv(fixture, extra) });
const ghCalls = (fixture) => (existsSync(join(fixture.base, "gh", "calls.log")) ? readFileSync(join(fixture.base, "gh", "calls.log"), "utf8") : "");
const runCacheOf = (fixture) => join(rustGit(fixture.tree, "rev-parse", "--path-format=absolute", "--git-dir"), "gpui-checks-ci-runs.json");

function blockMessageWithGh(fixture, extra = {}) {
  return spawnSync("python3", [guardOf(shared)], {
    input: JSON.stringify({ tool_input: { command: "git push" }, cwd: fixture.tree }),
    encoding: "utf8",
    env: quietEnv(ghEnv(fixture, extra)),
  }).stderr;
}

test("a passing Agent check run on CI lets the push through only for the Rust change it checked", () => {
  const fixture = rustFixture();
  const { tree } = fixture;
  mkdirSync(join(fixture.base, "gh"), { recursive: true });
  commitFile(tree, "crates/ardia-ui/src/lib.rs", "pub fn before_ci() {}\n");
  const earlier = rustGit(tree, "rev-parse", "HEAD");
  commitFile(tree, "crates/ardia-ui/src/lib.rs", "pub fn on_ci() {}\n");
  const pushed = rustGit(tree, "rev-parse", "HEAD");
  assert.equal(pushWithGh(fixture), "blocked", "no CI record yet");
  ciRun(fixture, earlier);
  assert.equal(pushWithGh(fixture), "blocked", "a run for a different Rust change");
  ciRun(fixture, pushed, { conclusion: "failure" });
  assert.equal(pushWithGh(fixture), "blocked", "a failed run");
  ciRun(fixture, pushed, { path: ".github/workflows/gpui.yml" });
  assert.equal(pushWithGh(fixture), "blocked", "a run of another workflow");
  ciRun(fixture, pushed, { branch: "agent-check/slottest" });
  assert.equal(pushWithGh(fixture), "blocked", "a workflow taken from a branch, not main");
  ciRun(fixture, pushed, { steps: "fmt test" });
  assert.equal(pushWithGh(fixture), "blocked", "a run without clippy");
  ciRun(fixture, pushed, { steps: "lint" });
  assert.equal(pushWithGh(fixture), "blocked", "a lint-only run");
  const passing = ciRun(fixture, pushed);
  assert.equal(pushWithGh(fixture), "allowed");
  assert.match(ghCalls(fixture), new RegExp(`actions/runs/${passing}`));
});

test("a passing Agent check run in this Mac's shared CI status cache counts without a GitHub call", () => {
  const fixture = rustFixture();
  mkdirSync(join(fixture.base, "gh"), { recursive: true });
  commitFile(fixture.tree, "crates/ardia-ui/src/lib.rs", "pub fn from_the_shared_cache() {}\n");
  const pushed = rustGit(fixture.tree, "rev-parse", "HEAD");
  const cache = join(fixture.base, "ci-cache", "ardia-browser--ardia@0123456789ab");
  const olderCode = join(fixture.base, "ci-cache", "ardia-browser--ardia");
  mkdirSync(cache, { recursive: true });
  mkdirSync(olderCode, { recursive: true });
  writeFileSync(ciRecordOf(fixture.tree), "run 4242\n");
  const title = `agent-check ${pushed} slottest-1-2: scripts/gpui-checks.sh --crates all fmt clippy test`;
  const cached = (conclusion, status = "completed", age = 0, folder = cache) =>
    writeFileSync(join(folder, "status.json"), JSON.stringify({ repo: "ardia-browser/ardia", runs: { 4242: { id: 4242, path: ".github/workflows/agent-check.yml", event: "workflow_dispatch", status, conclusion, head_branch: "main", display_title: title, fetched_at: Date.now() / 1000 - age } } }));
  cached(null, "in_progress");
  assert.equal(pushWithGh(fixture), "blocked", "a run still going doesn't count");
  cached("failure");
  const beforeFailed = ghCalls(fixture).length;
  assert.equal(pushWithGh(fixture), "blocked", "a failed run doesn't count");
  assert.doesNotMatch(ghCalls(fixture).slice(beforeFailed), /4242|graphql/, "a failed run in the cache needs no GitHub call either");
  cached("failure", "completed", 3600);
  const beforeOld = ghCalls(fixture).length;
  assert.equal(pushWithGh(fixture), "blocked");
  assert.match(ghCalls(fixture).slice(beforeOld), /4242|graphql/, "a cached failure an hour old is checked with GitHub again (the run may have been re-run)");
  cached("success");
  const before = ghCalls(fixture).length;
  assert.equal(pushWithGh(fixture), "allowed");
  assert.doesNotMatch(ghCalls(fixture).slice(before), /4242|graphql/, "confirmed from the shared cache, with no GitHub call");
  cached(null, "in_progress", 60, olderCode);
  const beforeTwo = ghCalls(fixture).length;
  assert.equal(pushWithGh(fixture), "allowed", "a stale record from a poller running other code doesn't hide the fresher one");
  assert.doesNotMatch(ghCalls(fixture).slice(beforeTwo), /4242|graphql/);
  rmSync(cache, { recursive: true, force: true });
  cached("success", "completed", 0, olderCode);
  const beforeOlder = ghCalls(fixture).length;
  assert.equal(pushWithGh(fixture), "allowed", "a cache kept by a poller from other code still counts");
  assert.doesNotMatch(ghCalls(fixture).slice(beforeOlder), /4242|graphql/);
  const record = (folder, conclusion, updatedAt, age) => {
    mkdirSync(folder, { recursive: true });
    writeFileSync(join(folder, "status.json"), JSON.stringify({ repo: "ardia-browser/ardia", runs: { 4242: { id: 4242, path: ".github/workflows/agent-check.yml", event: "workflow_dispatch", status: "completed", conclusion, head_branch: "main", display_title: title, updated_at: updatedAt, fetched_at: Date.now() / 1000 - age } } }));
  };
  record(cache, "failure", "2026-11-30T12:00:40Z", 30);
  record(olderCode, "success", "2026-11-30T12:00:10Z", 10);
  assert.equal(pushWithGh(fixture), "blocked", "a rerun's newer failure wins over an earlier success a poller wrote later");
});

function guardOutput(command) {
  const result = spawnSync("python3", [guardOf(shared)], { input: JSON.stringify({ tool_input: { command }, cwd: shared }), encoding: "utf8", env: { ...process.env, CLAUDE_PROJECT_DIR: shared } });
  return { status: result.status, hint: result.stdout ? JSON.parse(result.stdout).hookSpecificOutput?.additionalContext ?? "" : "" };
}

test("polling GitHub's CI status in a loop is allowed with a pointer to scripts/agent/ci-status", () => {
  for (const command of [
    "while true; do gh pr checks 5410; sleep 30; done",
    "until gh run view 46505095613 --json status | grep -q completed; do sleep 60; done",
    "gh run watch 46505095613",
    "gh pr checks 5410 --watch",
    "scripts/agent/await --timeout 500 --every 30 -- bash -c 'gh pr checks 5410 | grep -q pass'",
    "for i in 1 2 3; do gh api repos/{owner}/{repo}/commits/abc/check-runs; sleep 90; done",
    "while true\ndo\n  gh pr checks 5410\ndone",
  ]) {
    const { status, hint } = guardOutput(command);
    assert.equal(status, 0, command);
    assert.match(hint, /scripts\/agent\/ci-status --wait <pr> --until green/, command);
  }
  for (const command of ["gh pr checks 5410", "gh run view 46505095613 --log-failed", "while true; do make; sleep 5; done", "gh pr create --fill"]) {
    const { status, hint } = guardOutput(command);
    assert.equal(status, 0, command);
    assert.equal(hint, "", command);
  }
});

test("cargo run outside the cargo slots is allowed with a pointer to scripts/agent/run", () => {
  for (const command of [
    "cargo test -p ardia-app --lib",
    "cd /tmp/x && CARGO_TARGET_DIR=/tmp/t cargo check --target x86_64-unknown-linux-gnu -p gpui_platform",
    "cargo clippy --all-targets -- -D warnings",
    "for c in a b; do cargo build -p $c; done",
    "scripts/agent/run -- cargo check && cargo test",
    "scripts/agent/run -- cargo check; cargo test -p ardia-ui",
    "FILTER='foo|bar' cargo test",
    "bash -c 'cargo build -p ardia-app'",
    "bash -lc 'cargo test -p ardia-ui'",
    "cargo --quiet check -p ardia-app",
    "cargo +1.100.0 --color never clippy --all-targets",
    "echo $(cargo build -p ardia-app)",
    "scripts/agent/deadline --timeout 600 -- cargo test",
  ]) {
    const { status, hint } = guardOutput(command);
    assert.equal(status, 0, command);
    assert.match(hint, /scripts\/agent\/run -- cargo/, command);
  }
  for (const command of [
    "scripts/agent/run -- cargo test -p ardia-app",
    "scripts/agent/run --check -- cargo clippy --all-targets",
    "scripts/agent/locked cargo -- cargo build -p ardia-app",
    "cargo fmt --all",
    "cargo --version",
    "bash scripts/build.sh cargo test",
    "rg 'cargo test' docs",
    "rg 'cargo check|cargo test' .",
    "scripts/agent/locked cargo -- bash -c 'cargo check && cargo test'",
    "echo 'run cargo test; then cargo build'",
  ]) {
    const { status, hint } = guardOutput(command);
    assert.equal(status, 0, command);
    assert.equal(hint, "", command);
  }
});

test("a CI record that GitHub can't confirm doesn't count", () => {
  const fixture = rustFixture();
  commitFile(fixture.tree, "crates/ardia-ui/src/lib.rs", "pub fn unconfirmed() {}\n");
  ciRun(fixture, rustGit(fixture.tree, "rev-parse", "HEAD"));
  writeFileSync(ciRecordOf(fixture.tree), "run 777\n");
  assert.equal(pushWithGh(fixture), "blocked");
});

test("a CI run whose crate list scripts/agent/run quoted with printf %q, commas escaped, still names those crates", () => {
  const fixture = rustFixture();
  commitFile(fixture.tree, "crates/ardia-ui/src/lib.rs", "pub fn quoted_crates() {}\n");
  const pushed = rustGit(fixture.tree, "rev-parse", "HEAD");
  ciRun(fixture, pushed, { crates: "ardia-app\\,ardia-state" });
  assert.equal(pushWithGh(fixture), "blocked", "the escaped list leaves out the crate the push touched");
  ciRun(fixture, pushed, { crates: "ardia-app\\,ardia-ui" });
  assert.equal(pushWithGh(fixture), "allowed");
});

test("a recorded CI run whose commit is gone skips only its own record, and still counts for nothing", () => {
  const fixture = rustFixture();
  commitFile(fixture.tree, "crates/ardia-ui/src/lib.rs", "pub fn pruned_record() {}\n");
  const pushed = rustGit(fixture.tree, "rev-parse", "HEAD");
  const pruned = ciRun(fixture, "d".repeat(40));
  assert.equal(pushWithGh(fixture), "blocked", "a record for a commit this clone lacks is not a passing run");
  const passing = ciRun(fixture, pushed);
  writeFileSync(ciRecordOf(fixture.tree), `run ${passing}\nrun ${pruned}\n`);
  assert.equal(pushWithGh(fixture), "allowed");
  writeFileSync(ciRecordOf(fixture.tree), `run ${pruned}\nrun ${passing}\n`);
  assert.equal(pushWithGh(fixture), "allowed");
});

test("a recorded checks run covers a Rust path git would quote", () => {
  const { tree } = rustFixture();
  commitFile(tree, "crates/ardia-ui/src/h\u00e9llo.rs", "pub fn accented() {}\n");
  passingChecks(tree);
  assert.match(readFileSync(markerOf(tree), "utf8"), /^change [0-9a-f]{40} crates\/ardia-ui\/src\/h\u00e9llo\.rs$/m);
  assert.match(readFileSync(markerOf(tree), "utf8"), /^tested ardia-ui$/m);
  assert.equal(push(tree), "allowed");
});

function githubFixtureWithCiRun(options = {}) {
  const fixture = rustFixture();
  rustGit(fixture.tree, "remote", "set-url", "origin", "https://github.com/example/ardia.git");
  commitFile(fixture.tree, "crates/ardia-ui/src/lib.rs", "pub fn on_ci() {}\n");
  fixture.run = ciRun(fixture, rustGit(fixture.tree, "rev-parse", "HEAD"), options);
  return fixture;
}

test("a CI run is confirmed through GraphQL without a REST call", () => {
  const fixture = githubFixtureWithCiRun();
  assert.equal(pushWithGh(fixture, { FAKE_GH_GRAPHQL: "1", FAKE_GH_REST_LIMIT: "1" }), "allowed");
  const calls = ghCalls(fixture);
  assert.match(calls, new RegExp(`^api graphql -f query=query\\{r${fixture.run}: resource\\(url: "https://github\\.com/example/ardia/actions/runs/${fixture.run}"\\)`, "m"));
  assert.doesNotMatch(calls, /repos\/\{owner\}/);
});

test("a confirmed CI run is remembered, so a spent rate limit doesn't block the next push", () => {
  const fixture = githubFixtureWithCiRun();
  assert.equal(pushWithGh(fixture, { FAKE_GH_GRAPHQL: "1" }), "allowed");
  const before = ghCalls(fixture);
  assert.equal(pushWithGh(fixture, { FAKE_GH_GRAPHQL_LIMIT: "1", FAKE_GH_REST_LIMIT: "1" }), "allowed");
  assert.equal(ghCalls(fixture), before);
});

test("a spent rate limit says so instead of a generic block, and REST still answers when only GraphQL is spent", () => {
  const fixture = githubFixtureWithCiRun();
  const spent = { FAKE_GH_GRAPHQL_LIMIT: "1", FAKE_GH_REST_LIMIT: "1" };
  assert.equal(pushWithGh(fixture, spent), "blocked");
  assert.match(blockMessageWithGh(fixture, spent), /rate limit is spent, so the guard couldn't confirm the CI runs/);
  assert.equal(pushWithGh(fixture, { FAKE_GH_GRAPHQL_LIMIT: "1" }), "allowed");
});

test("a failed CI run is never remembered and isn't blamed on the rate limit", () => {
  const fixture = githubFixtureWithCiRun({ conclusion: "failure" });
  assert.equal(pushWithGh(fixture, { FAKE_GH_GRAPHQL: "1" }), "blocked");
  assert.equal(existsSync(runCacheOf(fixture)), false);
  assert.doesNotMatch(blockMessageWithGh(fixture, { FAKE_GH_GRAPHQL: "1" }), /rate limit/);
});


test("pushes outside a repository with gpui-checks are never judged", () => {
  assert.equal(push(clone, "git push"), "allowed");
});

function launch(directory, args, { command = "git status", extra = {} } = {}) {
  return spawnSync(join(directory, "scripts", "agent", "guard-launch"), args, {
    cwd: directory,
    input: JSON.stringify({ tool_input: { command }, cwd: directory }),
    encoding: "utf8",
    env: quietEnv(extra),
  });
}

const commonOf = (directory) => rustGit(directory, "rev-parse", "--path-format=absolute", "--git-common-dir");

test("the launcher runs origin/main's guard, not the checkout's own copy", () => {
  const { tree, origin } = rustFixture();
  const guardPath = join(tree, "scripts", "agent", "guard-git");
  rustGit(tree, "switch", "-q", "main");
  writeFileSync(guardPath, '#!/bin/sh\necho "newest guard" >&2\nexit 2\n');
  rustGit(tree, "commit", "-q", "-am", "newer guard");
  rustGit(tree, "push", "-q", "origin", "main");
  rustGit(tree, "switch", "-q", "topic");
  assert.notEqual(readFileSync(guardPath, "utf8"), '#!/bin/sh\necho "newest guard" >&2\nexit 2\n');
  const newest = launch(tree, ["guard-git"]);
  assert.equal(newest.status, 2);
  assert.match(newest.stderr, /newest guard/);
  rustGit(tree, "update-ref", "-d", "refs/remotes/origin/main");
  const fallback = launch(tree, ["guard-git"], { command: "git status" });
  assert.equal(fallback.status, 0, fallback.stderr);
  assert.ok(existsSync(origin));
});

test("the launcher's cached guard still knows which checkout is shared", () => {
  const { base, tree } = rustFixture();
  const side = join(base, "side");
  rustGit(tree, "worktree", "add", "-q", "-b", "side", side, "origin/main");
  assert.equal(launch(tree, ["guard-git"], { command: "git stash" }).status, 2);
  assert.equal(launch(side, ["guard-git"], { command: "git stash" }).status, 0);
  assert.equal(launch(side, ["guard-git"], { command: `cd ${tree} && git stash` }).status, 2);
  const store = join(commonOf(tree), "ardia-guard");
  assert.ok(execFileSync("ls", [store], { encoding: "utf8" }).split("\n").some((name) => name.startsWith("guard-git-")));
});

test("the launcher installs a pre-push hook that every worktree's plain git push runs", () => {
  const { base, tree } = rustFixture();
  const side = join(base, "side");
  rustGit(tree, "worktree", "add", "-q", "-b", "side", side, "origin/main");
  assert.equal(launch(tree, ["--install"]).status, 0);
  const common = commonOf(tree);
  assert.ok(existsSync(join(common, "hooks", "pre-push")));
  assert.ok(existsSync(join(common, "ardia-guard", "guard-launch")));

  commitFile(side, "docs/notes.md", "notes\n");
  assert.equal(gitResult(side, ["push", "-q", "origin", "side"]).status, 0);

  commitFile(side, "crates/ardia-ui/src/lib.rs", "pub fn unchecked() {}\n");
  const blocked = gitResult(side, ["push", "-q", "origin", "side"]);
  assert.notEqual(blocked.status, 0);
  assert.match(blocked.stderr, /Blocked: this push carries Rust changes/);
  assert.notEqual(rustGit(side, "rev-parse", "HEAD"), rustGit(side, "rev-parse", "origin/side"));

  const skipped = gitResult(side, ["push", "-q", "origin", "side"], { ARDIA_SKIP_PUSH_CHECKS: "1" });
  assert.equal(skipped.status, 0, skipped.stderr);
  assert.match(readFileSync(join(common, "ardia-skipped-push-checks.log"), "utf8"), /\tgit push origin\n$/);

  assert.equal(gitResult(side, ["push", "-q", "origin", "HEAD:refs/heads/agent-check/snapshot"]).status, 0);
  assert.equal(push(side, "git push origin HEAD:refs/heads/agent-check/snapshot"), "allowed");

  commitFile(side, "crates/ardia-ui/src/lib.rs", "pub fn checked() {}\n");
  assert.notEqual(gitResult(side, ["push", "-q", "origin", "HEAD:refs/heads/checked"]).status, 0);
  passingChecks(side);
  const allowed = gitResult(side, ["push", "-q", "origin", "HEAD:refs/heads/checked"]);
  assert.equal(allowed.status, 0, allowed.stderr);
  assert.equal(gitResult(side, ["push", "-q", "origin", "--delete", "checked"]).status, 0);
});

test("the launcher leaves a pre-push hook it didn't write, and a core.hooksPath, alone", () => {
  const { tree } = rustFixture();
  const hook = join(commonOf(tree), "hooks", "pre-push");
  mkdirSync(dirname(hook), { recursive: true });
  writeFileSync(hook, "#!/bin/sh\nexit 0\n");
  launch(tree, ["--install"]);
  assert.equal(readFileSync(hook, "utf8"), "#!/bin/sh\nexit 0\n");

  const other = rustFixture();
  rustGit(other.tree, "config", "core.hooksPath", ".githooks");
  launch(other.tree, ["--install"]);
  assert.equal(existsSync(join(commonOf(other.tree), "hooks", "pre-push")), false);
});

const meadow = join(root, "meadow");
const meadowTree = join(meadow, "tree");
const meadowOrigin = join(meadow, "origin.git");
const meadowScene = "apps/site/src/scripts/meadow/scene.ts";
const meadowCopy = "packages/shaders/assets/meadow/index.html";
const fakeMeadow = `import { appendFileSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
if (process.env.FAKE_MEADOW_LOG) appendFileSync(process.env.FAKE_MEADOW_LOG, process.cwd() + "\\n");
const scene = readFileSync("${meadowScene}", "utf8");
let copy = null;
try { copy = readFileSync("${meadowCopy}", "utf8"); } catch {}
if (process.argv.includes("--check")) {
  if (copy !== scene) { console.error("packages/shaders/assets/meadow is out of date (index.html): run node packages/shaders/scripts/meadow.mjs"); process.exit(1); }
} else {
  mkdirSync("packages/shaders/assets/meadow", { recursive: true });
  writeFileSync("${meadowCopy}", scene);
}
`;

function meadowGenerate() {
  execFileSync("node", ["packages/shaders/scripts/meadow.mjs"], { cwd: meadowTree });
}

function meadowCommit(message) {
  rustGit(meadowTree, "add", "-A", "apps", "packages");
  rustGit(meadowTree, "commit", "-q", "-m", message);
}

function meadowVerdict(command = "git push", extraEnv = {}) {
  const result = spawnSync("python3", [guardOf(shared)], { input: JSON.stringify({ tool_input: { command }, cwd: meadowTree }), encoding: "utf8", env: quietEnv(extraEnv) });
  return { verdict: result.status === 2 ? "blocked" : result.status === 0 ? "allowed" : `status ${result.status}: ${result.stderr}`, message: result.stderr };
}

mkdirSync(join(meadowTree, "packages", "shaders", "scripts"), { recursive: true });
mkdirSync(join(meadowTree, "apps", "site", "src", "scripts", "meadow"), { recursive: true });
mkdirSync(join(meadowTree, "node_modules", "esbuild"), { recursive: true });
writeFileSync(join(meadowTree, ".gitignore"), "node_modules\n");
writeFileSync(join(meadowTree, "packages", "shaders", "scripts", "meadow.mjs"), fakeMeadow);
writeFileSync(join(meadowTree, meadowScene), "export const dawn = 1;\n");
meadowGenerate();
execFileSync("git", ["init", "-q", "--bare", "-b", "main", meadowOrigin], { env: quietEnv() });
rustGit(meadowTree, "init", "-q", "-b", "main");
rustGit(meadowTree, "add", ".");
rustGit(meadowTree, "commit", "-q", "-m", "init");
rustGit(meadowTree, "remote", "add", "origin", meadowOrigin);
rustGit(meadowTree, "push", "-q", "-u", "origin", "main");
rustGit(meadowTree, "switch", "-q", "-c", "site");

test("a push that changes the site's meadow without regenerating its copies is refused with the command that fixes it", () => {
  writeFileSync(join(meadowTree, meadowScene), "export const dawn = 2;\n");
  meadowCommit("site: new dawn");
  for (const command of ["git push", "git push -u origin site", "git push origin HEAD:main"]) {
    assert.equal(meadowVerdict(command).verdict, "blocked", command);
  }
  const { message } = meadowVerdict();
  assert.equal(message.trim().split("\n").length, 1);
  assert.match(message, /packages\/shaders\/assets\/meadow and packages\/shaders\/windows\/meadow\/page\.ts/);
  assert.match(message, /apps\/site\/src\/scripts\/meadow\/scene\.ts/);
  assert.match(message, /`node packages\/shaders\/scripts\/meadow\.mjs`/);
});

test("a regenerated copy in a working tree the push does not carry still leaves the push refused", () => {
  meadowGenerate();
  assert.equal(meadowVerdict().verdict, "blocked");
});

test("a push that regenerates the meadow's copies with the change is allowed", () => {
  meadowCommit("meadow: regenerate");
  assert.equal(meadowVerdict().verdict, "allowed");
  assert.equal(meadowVerdict("git push origin HEAD:main").verdict, "allowed");
});

test("a hand edit of a generated meadow copy is refused", () => {
  writeFileSync(join(meadowTree, meadowCopy), "edited by hand\n");
  meadowCommit("meadow: hand edit");
  assert.equal(meadowVerdict().verdict, "blocked");
  rustGit(meadowTree, "revert", "--no-edit", "HEAD");
  assert.equal(meadowVerdict().verdict, "allowed");
});

test("a meadow change with no node_modules says how to install them", () => {
  writeFileSync(join(meadowTree, meadowScene), "export const dawn = 3;\n");
  meadowGenerate();
  meadowCommit("site: dawn 3");
  rmSync(join(meadowTree, "node_modules"), { recursive: true, force: true });
  const { verdict, message } = meadowVerdict();
  assert.equal(verdict, "blocked");
  assert.match(message, /needs the esbuild package/);
  assert.match(message, /scripts\/agent\/worktree-setup/);
  mkdirSync(join(meadowTree, "node_modules", "esbuild"), { recursive: true });
  assert.equal(meadowVerdict().verdict, "allowed");
});

test("only the session environment skips the meadow check, and the skip is logged once", () => {
  writeFileSync(join(meadowTree, meadowScene), "export const dawn = 4;\n");
  meadowCommit("site: dawn 4");
  assert.equal(meadowVerdict("ARDIA_SKIP_PUSH_CHECKS=1 git push").verdict, "blocked");
  assert.equal(meadowVerdict("git push", { ARDIA_SKIP_PUSH_CHECKS: "1" }).verdict, "allowed");
  const log = join(rustGit(meadowTree, "rev-parse", "--path-format=absolute", "--git-common-dir"), "ardia-skipped-push-checks.log");
  assert.equal(readFileSync(log, "utf8").split("\n").filter(Boolean).length, 1);
});

test("meadow changes that came from origin/main are not the pusher's", () => {
  rustGit(meadowTree, "push", "-q", "origin", "HEAD:main");
  rustGit(meadowTree, "fetch", "-q", "origin");
  rustGit(meadowTree, "switch", "-q", "-c", "after-main", "origin/main");
  writeFileSync(join(meadowTree, "README.md"), "docs\n");
  rustGit(meadowTree, "add", "README.md");
  rustGit(meadowTree, "commit", "-q", "-m", "docs");
  assert.equal(meadowVerdict().verdict, "allowed");
});

const conventions = join(root, "conventions");
const conventionsTree = join(conventions, "tree");
const conventionsOrigin = join(conventions, "origin.git");
const checkerSources = join(agentDir, "..", "..", "apps", "browser");
const helloFile = "apps/browser/src/state/hello/hello.ts";

function conventionsCommit(path, text, message = path) {
  write(conventionsTree, path, text);
  rustGit(conventionsTree, "add", "-A");
  rustGit(conventionsTree, "commit", "-q", "-m", message);
}

function conventionsVerdict(command = "git push", extraEnv = {}) {
  const result = spawnSync("python3", [guardOf(shared)], { input: JSON.stringify({ tool_input: { command }, cwd: conventionsTree }), encoding: "utf8", env: quietEnv(extraEnv) });
  return { verdict: result.status === 2 ? "blocked" : result.status === 0 ? "allowed" : `status ${result.status}: ${result.stderr}`, message: result.stderr };
}

function conventionsPrePush() {
  const head = rustGit(conventionsTree, "rev-parse", "HEAD");
  return spawnSync("python3", [guardOf(shared), "--pre-push", "origin"], {
    cwd: conventionsTree,
    input: `refs/heads/topic ${head} refs/heads/topic ${"0".repeat(40)}\n`,
    encoding: "utf8",
    env: quietEnv(),
  });
}

write(conventionsTree, "apps/browser/src/conventions.test.mjs", readFileSync(join(checkerSources, "src", "conventions.test.mjs"), "utf8"));
for (const name of ["houseRules.mjs", "scanners.mjs"]) {
  write(conventionsTree, `apps/browser/scripts/conventions/${name}`, readFileSync(join(checkerSources, "scripts", "conventions", name), "utf8"));
}
write(conventionsTree, "apps/browser/src/conventions-baseline.json", `${JSON.stringify({ "bare-sleep": { "scripts/old-wait.sh": 1 } })}\n`);
write(conventionsTree, "packages/ardiacore/src/engine/generated/manifest.json", '{"modules":{}}\n');
write(conventionsTree, "scripts/old-wait.sh", "#!/bin/sh\nsleep 5\n");
write(conventionsTree, helloFile, "export const hello = 1;\n");
execFileSync("git", ["init", "-q", "--bare", "-b", "main", conventionsOrigin], { env: quietEnv() });
rustGit(conventionsTree, "init", "-q", "-b", "main");
rustGit(conventionsTree, "add", ".");
rustGit(conventionsTree, "commit", "-q", "-m", "init");
rustGit(conventionsTree, "remote", "add", "origin", conventionsOrigin);
rustGit(conventionsTree, "push", "-q", "-u", "origin", "main");
rustGit(conventionsTree, "switch", "-q", "-c", "topic");

test("a push that adds a stray comment is refused with the convention, the file and how to see it", () => {
  conventionsCommit(helloFile, "export const hello = 1;\n// a note for later\nexport const more = 2;\n");
  for (const command of ["git push", "git push -u origin topic", "git push origin HEAD:main"]) {
    assert.equal(conventionsVerdict(command).verdict, "blocked", command);
  }
  const { message } = conventionsVerdict();
  assert.equal(message.trim().split("\n").length, 1);
  assert.match(message, /a new comments violation in apps\/browser\/src\/state\/hello\/hello\.ts \(1\)/);
  assert.match(message, /--show apps\/browser\/src\/state\/hello\/hello\.ts/);
});

test("plain git push is refused the same way by the pre-push hook", () => {
  const result = conventionsPrePush();
  assert.equal(result.status, 1);
  assert.match(result.stderr, /comments violation in apps\/browser\/src\/state\/hello\/hello\.ts/);
});

test("a push that removes the comment again is allowed", () => {
  conventionsCommit(helloFile, "export const hello = 1;\nexport const more = 2;\n");
  assert.equal(conventionsVerdict().verdict, "allowed");
  assert.equal(conventionsPrePush().status, 0);
});

test("a bare sleep in a script the push adds is refused", () => {
  conventionsCommit("scripts/wait-for-it.sh", "#!/bin/sh\nsleep 3\n");
  const { verdict, message } = conventionsVerdict();
  assert.equal(verdict, "blocked");
  assert.match(message, /a new bare-sleep violation in scripts\/wait-for-it\.sh/);
  rustGit(conventionsTree, "revert", "--no-edit", "HEAD");
  assert.equal(conventionsVerdict().verdict, "allowed");
});

test("fixing a baselined violation without lowering its entry is refused, naming the command that lowers it", () => {
  conventionsCommit("scripts/old-wait.sh", "#!/bin/sh\necho ready\n");
  const { verdict, message } = conventionsVerdict();
  assert.equal(verdict, "blocked");
  assert.match(message, /scripts\/old-wait\.sh now has fewer bare-sleep violations/);
  assert.match(message, /--write-baseline/);
  conventionsCommit("apps/browser/src/conventions-baseline.json", "{}\n");
  assert.equal(conventionsVerdict().verdict, "allowed");
});

test("a baseline edit is checked against every file, not only the ones the push changes", () => {
  rustGit(conventionsTree, "switch", "-q", "-c", "lowered", "origin/main");
  conventionsCommit("apps/browser/src/conventions-baseline.json", "{}\n");
  const { verdict, message } = conventionsVerdict();
  assert.equal(verdict, "blocked");
  assert.match(message, /a new bare-sleep violation in scripts\/old-wait\.sh/);
});

test("a violation the push did not bring is not the pusher's", () => {
  rustGit(conventionsTree, "switch", "-q", "-c", "unrelated", "origin/main");
  conventionsCommit("README.md", "notes\n");
  assert.equal(conventionsVerdict().verdict, "allowed");
});

test("only the session environment skips the conventions check", () => {
  rustGit(conventionsTree, "switch", "-q", "-c", "skipped", "origin/main");
  conventionsCommit(helloFile, "export const hello = 1;\n// skipped note\n");
  assert.equal(conventionsVerdict("ARDIA_SKIP_PUSH_CHECKS=1 git push").verdict, "blocked");
  assert.equal(conventionsVerdict("git push", { ARDIA_SKIP_PUSH_CHECKS: "1" }).verdict, "allowed");
});

test("a copy check reads the pushed commit from an archive, never the working tree", () => {
  rustGit(meadowTree, "switch", "-q", "-c", "archived", "origin/main");
  writeFileSync(join(meadowTree, meadowScene), "export const dawn = 5;\n");
  meadowGenerate();
  meadowCommit("site: dawn 5 with its copy");
  const log = join(meadow, "cwd.log");
  assert.equal(meadowVerdict("git push", { FAKE_MEADOW_LOG: log }).verdict, "allowed");
  const ran = readFileSync(log, "utf8").trim().split("\n");
  assert.equal(ran.length, 1);
  assert.ok(!ran[0].startsWith(meadowTree) && !ran[0].startsWith(realpathSync(meadowTree)), ran[0]);
  assert.equal(existsSync(ran[0]), false, "the archive is removed after the check");
});

function brokenFixture(name = "broken") {
  const tree = join(root, name, "tree");
  const origin = join(root, name, "origin.git");
  write(tree, "packages/shaders/scripts/meadow.mjs", fakeMeadow);
  write(tree, meadowScene, "export const dawn = 1;\n");
  write(tree, "scripts/gpui-checks.sh", "#!/bin/sh\nexit 0\n");
  chmodSync(join(tree, "scripts", "gpui-checks.sh"), 0o644);
  write(tree, "crates/ardia-ui/src/lib.rs", "pub fn ui() {}\n");
  write(tree, ".gitignore", "node_modules\n");
  mkdirSync(join(tree, "node_modules", "esbuild"), { recursive: true });
  execFileSync("node", ["packages/shaders/scripts/meadow.mjs"], { cwd: tree });
  execFileSync("git", ["init", "-q", "--bare", "-b", "main", origin], { env: quietEnv() });
  rustGit(tree, "init", "-q", "-b", "main");
  rustGit(tree, "add", ".");
  rustGit(tree, "commit", "-q", "-m", "init");
  rustGit(tree, "remote", "add", "origin", origin);
  rustGit(tree, "push", "-q", "-u", "origin", "main");
  rustGit(tree, "switch", "-q", "-c", "topic");
  return tree;
}

function verdictIn(tree, command = "git push") {
  const result = spawnSync("python3", [guardOf(shared)], { input: JSON.stringify({ tool_input: { command }, cwd: tree }), encoding: "utf8", env: quietEnv() });
  return { verdict: result.status === 2 ? "blocked" : result.status === 0 ? "allowed" : `status ${result.status}: ${result.stderr}`, message: result.stderr };
}

test("a Rust check that cannot start refuses a Rust push and leaves the other checks running", () => {
  const tree = brokenFixture();
  write(tree, meadowScene, "export const dawn = 2;\n");
  rustGit(tree, "commit", "-q", "-am", "stale meadow");
  const stale = verdictIn(tree);
  assert.equal(stale.verdict, "blocked");
  assert.match(stale.message, /meadow copies/);
  rustGit(tree, "reset", "-q", "--hard", "origin/main");
  write(tree, "crates/ardia-ui/src/lib.rs", "pub fn more() {}\n");
  rustGit(tree, "commit", "-q", "-am", "rust");
  const rust = verdictIn(tree);
  assert.equal(rust.verdict, "blocked");
  assert.equal(rust.message.trim().split("\n").length, 1);
  assert.match(rust.message, /could not run/);
  assert.match(rust.message, /chmod \+x scripts\/gpui-checks\.sh/);
  rustGit(tree, "reset", "-q", "--hard", "origin/main");
  write(tree, "README.md", "docs\n");
  rustGit(tree, "add", "README.md");
  rustGit(tree, "commit", "-q", "-m", "docs");
  assert.equal(verdictIn(tree).verdict, "allowed");
});

test("a conventions checker that cannot scope a push refuses it instead of letting it through", () => {
  rustGit(conventionsTree, "switch", "-q", "-c", "unscoped", "origin/main");
  conventionsCommit("apps/browser/src/conventions.test.mjs", 'console.log("an old checker");\n');
  const { verdict, message } = conventionsVerdict();
  assert.equal(verdict, "blocked");
  assert.match(message, /could not run/);
  assert.match(message, /git fetch origin/);
});

test("a push that deletes a check's generator while changing its inputs is refused, not skipped", () => {
  rustGit(meadowTree, "switch", "-q", "-c", "no-generator", "origin/main");
  writeFileSync(join(meadowTree, meadowScene), "export const dawn = 6;\n");
  rmSync(join(meadowTree, "packages", "shaders", "scripts", "meadow.mjs"));
  meadowCommit("site: dawn 6 without the generator");
  const { verdict, message } = meadowVerdict();
  assert.equal(verdict, "blocked");
  assert.match(message, /deletes packages\/shaders\/scripts\/meadow\.mjs/);
});

test("a push that deletes the conventions baseline while changing scanned files is refused, not skipped", () => {
  rustGit(conventionsTree, "switch", "-q", "-c", "no-baseline", "origin/main");
  rmSync(join(conventionsTree, "apps", "browser", "src", "conventions-baseline.json"));
  conventionsCommit(helloFile, "export const hello = 7;\n");
  const { verdict, message } = conventionsVerdict();
  assert.equal(verdict, "blocked");
  assert.match(message, /deletes apps\/browser\/src\/conventions-baseline\.json/);
});

test("a push from a checkout git cannot resolve is refused, in both hooks", () => {
  const broken = join(root, "unresolvable");
  mkdirSync(broken, { recursive: true });
  writeFileSync(join(broken, ".git"), `gitdir: ${join(root, "missing-git-dir")}\n`);
  const claude = verdictIn(broken);
  assert.equal(claude.verdict, "blocked");
  assert.match(claude.message, /could not resolve/);
  const prePush = spawnSync("python3", [guardOf(shared), "--pre-push", "origin"], { cwd: broken, input: `refs/heads/x ${"1".repeat(40)} refs/heads/x ${"0".repeat(40)}\n`, encoding: "utf8", env: quietEnv() });
  assert.equal(prePush.status, 1);
  const nowhere = join(root, "not-a-repository");
  mkdirSync(nowhere, { recursive: true });
  assert.equal(verdictIn(nowhere).verdict, "allowed");
});

test("a diff git cannot compute refuses the push instead of reading as no changes", () => {
  const tree = brokenFixture("unreadable");
  write(tree, "apps/site/src/scripts/meadow/extra/scene.ts", "export const deep = 1;\n");
  rustGit(tree, "add", "-A");
  rustGit(tree, "commit", "-q", "-m", "deep scene");
  const subtree = rustGit(tree, "rev-parse", "HEAD:apps/site/src/scripts/meadow/extra");
  rmSync(join(tree, ".git", "objects", subtree.slice(0, 2), subtree.slice(2)));
  const { verdict, message } = verdictIn(tree);
  assert.equal(verdict, "blocked");
  assert.match(message, /could not judge/);
});

test("a changed file whose name git quotes is still checked", () => {
  rustGit(conventionsTree, "switch", "-q", "-c", "quoted", "origin/main");
  conventionsCommit("apps/browser/src/state/hello/h\u00e9llo.ts", "export const a = 1;\n// an accented note\n");
  const { verdict, message } = conventionsVerdict();
  assert.equal(verdict, "blocked");
  assert.match(message, /comments violation in apps\/browser\/src\/state\/hello\/h\u00e9llo\.ts/);
});

test("a LICENSE that changes which files are scanned gets the full scan", () => {
  rustGit(conventionsTree, "switch", "-q", "-c", "vendored", "origin/main");
  conventionsCommit("scripts/LICENSE", "MIT\n");
  const { verdict, message } = conventionsVerdict();
  assert.equal(verdict, "blocked");
  assert.match(message, /scripts\/old-wait\.sh now has fewer bare-sleep violations/);
});

test("fixture commits work where the developer signs every commit", () => {
  const config = join(root, "signing.gitconfig");
  writeFileSync(config, "[commit]\n\tgpgSign = true\n[tag]\n\tgpgSign = true\n[gpg]\n\tprogram = false\n");
  const before = process.env.GIT_CONFIG_GLOBAL;
  process.env.GIT_CONFIG_GLOBAL = config;
  try {
    const tree = brokenFixture("signed");
    assert.match(rustGit(tree, "rev-parse", "HEAD"), /^[0-9a-f]{40}$/);
  } finally {
    if (before === undefined) delete process.env.GIT_CONFIG_GLOBAL;
    else process.env.GIT_CONFIG_GLOBAL = before;
  }
});

test("the conventions baseline is judged by the checker of the same revision", () => {
  rustGit(conventionsTree, "switch", "-q", "-c", "paired", "origin/main");
  const older = rustGit(conventionsTree, "rev-parse", "HEAD");
  rustGit(conventionsTree, "switch", "-q", "-c", "stricter-main", "origin/main");
  const checker = join(conventionsTree, "apps", "browser", "src", "conventions.test.mjs");
  writeFileSync(checker, readFileSync(checker, "utf8").replace("const SIZE_CAP = { js: 400, native: 600 };", "const SIZE_CAP = { js: 1, native: 600 };"));
  rustGit(conventionsTree, "commit", "-q", "-am", "main: a stricter size rule");
  rustGit(conventionsTree, "push", "-q", "origin", "HEAD:main");
  rustGit(conventionsTree, "fetch", "-q", "origin");
  rustGit(conventionsTree, "switch", "-q", "paired");
  assert.equal(rustGit(conventionsTree, "rev-parse", "HEAD"), older);
  conventionsCommit(helloFile, "export const hello = 1;\nexport const two = 2;\n");
  assert.equal(conventionsVerdict().verdict, "allowed");
});


test("a lock take chained with anything but && is blocked, for every lock", () => {
  for (const command of [
    "scripts/agent/locked pointer --take bb3; open -g -n /tmp/Ardia.app",
    "scripts/agent/locked pointer --take bb3 --wait 60 || true; cua-driver click 10 10",
    "scripts/agent/locked pointer --take bb3\ncua-driver click 10 10",
    "scripts/agent/locked pointer --take bb3 | tee take.log; cua-driver click 10 10",
    "scripts/agent/locked pointer --take bb3 & cua-driver click 10 10",
    "AC_LOCK_ROOT=/tmp/x locked chromium --take bb3; autoninja -C out/Default",
    "cd /tmp && scripts/agent/locked xcodebuild --take bb3 --ttl 30; xcodebuild build",
    "if true; then scripts/agent/locked pointer --take bb3; open -g -n /tmp/Ardia.app; fi",
    'echo "$(scripts/agent/locked pointer --take bb3; open -g -n /tmp/Ardia.app)"',
    "result=$(scripts/agent/locked pointer --take bb3; drive)",
    "! scripts/agent/locked pointer --take bb3; drive",
    "env AC_LOCKED_AS=bb3 scripts/agent/locked pointer --take bb3; drive",
    "bash -c 'scripts/agent/locked pointer --take bb3; drive'",
    "env bash -c 'scripts/agent/locked pointer --take bb3; drive'",
    "nice -n 5 bash -o pipefail -lc 'scripts/agent/locked pointer --take bb3; drive'",
    "if scripts/agent/locked pointer --take bb3; then drive; fi",
    "if\n  scripts/agent/locked pointer --take bb3\nthen\n  drive\nfi",
    "until scripts/agent/locked pointer --take bb3 --wait 30; do echo waiting; done",
    "result=$(scripts/agent/locked pointer --take bb3); drive",
    "bash --noprofile -c 'scripts/agent/locked pointer --take bb3; drive'",
    "printf '%s\\n' locked pointer --take bb3; echo done",
    "echo 'locked pointer --take bb3; drive'",
    "bash /dev/null -c 'scripts/agent/locked pointer --take bb3; drive'",
    'scripts/agent/locked "pointer" --take bb3; drive',
    "scripts/agent/locked 'pointer' --take bb3; drive",
    "scripts/agent/locked pointer \\\n  --take bb3; drive",
    'echo "$(scripts/agent/locked pointer --take bb3)" && drive',
    "$(scripts/agent/locked pointer --take bb3) drive",
    'echo "$(scripts/agent/locked pointer --take bb3)" "$(drive)"',
    "(scripts/agent/locked pointer --take bb3); drive",
    "scripts/agent/locked pointer 2>/dev/null --take bb3; drive",
    'scripts/agent/locked pointer --take bb3 >"take && log"; drive',
    "! (scripts/agent/locked pointer --take bb3) && drive",
    "! scripts/agent/locked pointer --take bb3 && drive",
    ': >"$(scripts/agent/locked pointer --take bb3; drive)"',
    "cat <(scripts/agent/locked pointer --take bb3) && drive",
    "export result=$(scripts/agent/locked pointer --take bb3) && drive",
    "local result=$(scripts/agent/locked pointer --take bb3) && drive",
    'lock=pointer; scripts/agent/locked "$lock" --take bb3; drive',
    "scripts/agent/locked ${LOCK} --take bb3; drive",
    "! true | scripts/agent/locked pointer --take bb3 && drive",
    "{ scripts/agent/locked pointer --take bb3; drive; }",
    "scripts/agent/locked pointer --take bb3; # note\ndrive",
    "tee >(scripts/agent/locked pointer --take bb3) < log && drive",
    "cat < `scripts/agent/locked pointer --take bb3; drive`",
    "scripts/agent/locked pointer --take bb3\\ #note; drive",
    "scripts/agent/locked pointer --take bb3\\\t#note; drive",
    "scripts/agent/locked pointer --take bb3\\\n#note; drive",
  ]) {
    assert.equal(verdict(command), "blocked", command);
  }
});

test("a gated take, a take on its own and the single-command form all run", () => {
  for (const command of [
    "scripts/agent/locked pointer --take bb3 && { open -g -n /tmp/Ardia.app; cua-driver click 10 10; }",
    "scripts/agent/locked pointer --take bb3 --wait 60 && cua-driver click 10 10; scripts/agent/locked pointer --release bb3",
    "scripts/agent/locked pointer --take bb3",
    "scripts/agent/locked pointer --take bb3;",
    "scripts/agent/locked pointer -- cua-driver click 10 10; echo done",
    "scripts/agent/locked pointer --release bb3; echo released",
    "scripts/agent/locked pointer -- printf '%s\\n' --take; echo done",
    'echo "$(scripts/agent/locked pointer --take bb3 && drive)"',
    "result=$(scripts/agent/locked pointer --take bb3)",
    "result=$(scripts/agent/locked pointer --take bb3) && drive",
    'result="$(scripts/agent/locked pointer --take bb3)" && drive',
    "A=1 result=$(scripts/agent/locked pointer --take bb3) && drive",
    'scripts/agent/locked pointer --take "bb3" && drive',
    "scripts/agent/locked pointer --take bb3 > take.log",
    "scripts/agent/locked pointer --take bb3 > take.log 2>&1 && drive",
    'echo "$(scripts/agent/locked pointer --take bb3)"',
    "(scripts/agent/locked pointer --take bb3) && drive",
    "(scripts/agent/locked pointer --take bb3 --wait 60)",
    "scripts/agent/locked pointer --take bb3 # note",
    "scripts/agent/locked pointer --take bb3\\\\ # note; drive",
    "scripts/agent/locked pointer --take bb3\\ #note && drive",
    "{ scripts/agent/locked pointer --take bb3; }",
    "{ scripts/agent/locked pointer --take bb3; } && drive",
    'lock=pointer; scripts/agent/locked "$lock" --take bb3 && drive',
    "scripts/agent/locked pointer 2>/dev/null --take bb3 && drive",
    'scripts/agent/locked pointer --take bb3 >"take log" && drive',
    "grep -n -- --take scripts/agent/locked; echo done",
  ]) {
    assert.equal(verdict(command), "allowed", command);
  }
  const message = spawnSync("python3", [guardOf(shared)], {
    input: JSON.stringify({ tool_input: { command: "scripts/agent/locked pointer --take bb3; drive" }, cwd: shared }),
    encoding: "utf8",
  }).stderr;
  assert.match(message, /`locked pointer --take` is followed by `;`.*scripts\/agent\/locked pointer \[--as WHO\] -- <command>/);
});

function fixtureWithNewerChecksOnMain() {
  const fixture = rustFixture();
  const { base, tree } = fixture;
  const old = join(base, "old");
  rustGit(tree, "worktree", "add", "-q", "-b", "old-branch", old, "origin/main");
  rustGit(tree, "switch", "-q", "main");
  appendFileSync(join(tree, "scripts", "gpui-checks.sh"), ":\n");
  rustGit(tree, "commit", "-q", "-am", "newer gpui-checks");
  rustGit(tree, "push", "-q", "origin", "main");
  rustGit(tree, "switch", "-q", "topic");
  rustGit(tree, "merge", "-q", "--no-edit", "main");
  return { ...fixture, old };
}

test("running an old copy of an agent script is blocked, however it is started", () => {
  const { tree, old } = fixtureWithNewerChecksOnMain();
  for (const command of [
    "scripts/gpui-checks.sh --touched fmt clippy test",
    "./scripts/gpui-checks.sh fmt",
    "GPUI_CHECKS_CI=1 scripts/gpui-checks.sh --touched fmt",
    "bash scripts/gpui-checks.sh fmt",
    "nohup taskpolicy -b scripts/gpui-checks.sh fmt",
    "/bin/bash scripts/gpui-checks.sh fmt",
    "nice -n 19 scripts/gpui-checks.sh fmt",
    "taskpolicy -c utility scripts/gpui-checks.sh fmt",
    `${old}/scripts/gpui-checks.sh fmt`,
    "cd scripts && ./gpui-checks.sh fmt",
    "nice -n 10 bash scripts/gpui-checks.sh fmt",
    "bash -lc 'scripts/gpui-checks.sh fmt'",
    `bash -c "cd ${old} && scripts/gpui-checks.sh fmt"`,
    "env bash -c scripts/gpui-checks.sh",
    "nice -n 5 bash -o pipefail -lc 'scripts/gpui-checks.sh fmt'",
    "bash --noprofile --norc -c 'scripts/gpui-checks.sh fmt'",
    "bash -c -e 'scripts/gpui-checks.sh fmt'",
    "cat scripts/gpui-checks.sh",
    "command -v scripts/gpui-checks.sh",
  ]) {
    assert.equal(verdict(command, old), "blocked", command);
  }
  assert.equal(verdict("./gpui-checks.sh fmt", join(old, "scripts")), "blocked");
  assert.equal(verdict(`cd ${old} && scripts/gpui-checks.sh fmt`, tree), "blocked");
  assert.equal(verdict("../old/scripts/gpui-checks.sh fmt", tree), "blocked");
  assert.equal(verdict("bash ../old/scripts/gpui-checks.sh fmt", tree), "blocked");
  assert.match(blockMessage(old, "scripts/gpui-checks.sh fmt"), /is an old copy of an agent script.*merge origin\/main/);
});

test("a current copy, an edited copy, a release branch and a mere mention all run", () => {
  const { base, tree, old } = fixtureWithNewerChecksOnMain();
  assert.equal(verdict("scripts/gpui-checks.sh fmt", tree), "allowed");
  assert.equal(verdict("cat scripts/gpui-checks.sh; command -v scripts/gpui-checks.sh", tree), "allowed");
  assert.equal(verdict("git status; ls scripts", old), "allowed");
  appendFileSync(join(old, "scripts", "gpui-checks.sh"), "true\n");
  assert.equal(verdict("scripts/gpui-checks.sh fmt", old), "allowed");
  const release = join(base, "release");
  rustGit(tree, "worktree", "add", "-q", "-b", "release/9.9.9", release, rustGit(old, "rev-parse", "HEAD"));
  assert.equal(verdict("scripts/gpui-checks.sh fmt", release), "allowed");
});

test("an old copy refuses to run by itself, outside CI", () => {
  const { tree, old } = fixtureWithNewerChecksOnMain();
  const run = (directory, extra = {}) =>
    spawnSync(join(directory, "scripts", "gpui-checks.sh"), ["--inputs"], { cwd: directory, encoding: "utf8", env: quietEnv(extra) });
  const refused = run(old);
  assert.equal(refused.status, 65);
  assert.match(refused.stderr, /scripts\/gpui-checks\.sh: this is an old copy; origin\/main has a newer one/);
  assert.equal(run(old, { CI: "true" }).status, 0);
  assert.equal(run(tree).status, 0);
});

test("an old copy is still recognised when a merge took another branch's version of the script", () => {
  const fixture = rustFixture();
  const { base, tree } = fixture;
  const initial = rustGit(tree, "rev-parse", "HEAD");
  rustGit(tree, "switch", "-q", "main");
  appendFileSync(join(tree, "scripts", "gpui-checks.sh"), ":\n");
  rustGit(tree, "commit", "-q", "-am", "version B on main");
  const onB = join(base, "on-b");
  rustGit(tree, "worktree", "add", "-q", "--detach", onB, "HEAD");
  rustGit(tree, "switch", "-q", "-c", "side", initial);
  appendFileSync(join(tree, "scripts", "gpui-checks.sh"), "true\n");
  rustGit(tree, "commit", "-q", "-am", "version C on a side branch");
  rustGit(tree, "switch", "-q", "main");
  gitResult(tree, ["merge", "-q", "--no-edit", "side"]);
  rustGit(tree, "checkout", "side", "--", "scripts/gpui-checks.sh");
  rustGit(tree, "commit", "-q", "-am", "merge side, keeping C");
  rustGit(tree, "push", "-q", "origin", "main");
  assert.equal(verdict("scripts/gpui-checks.sh fmt", onB), "blocked");
  const refused = spawnSync(join(onB, "scripts", "gpui-checks.sh"), ["--inputs"], { cwd: onB, encoding: "utf8", env: quietEnv() });
  assert.equal(refused.status, 65, refused.stderr);
});


test("an old copy is recognised when its version only ever existed as a merge resolution", () => {
  const fixture = rustFixture();
  const { base, tree } = fixture;
  const initial = rustGit(tree, "rev-parse", "HEAD");
  rustGit(tree, "switch", "-q", "main");
  appendFileSync(join(tree, "scripts", "gpui-checks.sh"), ":\n");
  rustGit(tree, "commit", "-q", "-am", "version B on main");
  rustGit(tree, "switch", "-q", "-c", "side", initial);
  appendFileSync(join(tree, "scripts", "gpui-checks.sh"), "true\n");
  rustGit(tree, "commit", "-q", "-am", "version C on a side branch");
  rustGit(tree, "switch", "-q", "main");
  gitResult(tree, ["merge", "-q", "--no-edit", "side"]);
  appendFileSync(join(tree, "scripts", "gpui-checks.sh"), "true\n");
  writeFileSync(join(tree, "scripts", "gpui-checks.sh"), readFileSync(join(tree, "scripts", "gpui-checks.sh"), "utf8").replace(/^(<<<<<<<|=======|>>>>>>>).*\n/gm, ""));
  rustGit(tree, "commit", "-q", "-am", "merge side with a resolution of its own");
  const onResolution = join(base, "on-resolution");
  rustGit(tree, "worktree", "add", "-q", "--detach", onResolution, "HEAD");
  rustGit(tree, "switch", "-q", "-c", "replacement", initial);
  appendFileSync(join(tree, "scripts", "gpui-checks.sh"), "false || true\n");
  rustGit(tree, "commit", "-q", "-am", "version F on another branch");
  rustGit(tree, "switch", "-q", "main");
  gitResult(tree, ["merge", "-q", "--no-edit", "replacement"]);
  rustGit(tree, "checkout", "replacement", "--", "scripts/gpui-checks.sh");
  rustGit(tree, "commit", "-q", "-am", "merge the replacement, keeping F");
  rustGit(tree, "push", "-q", "origin", "main");
  assert.equal(verdict("scripts/gpui-checks.sh fmt", onResolution), "blocked");
  const refused = spawnSync(join(onResolution, "scripts", "gpui-checks.sh"), ["--inputs"], { cwd: onResolution, encoding: "utf8", env: quietEnv() });
  assert.equal(refused.status, 65, refused.stderr);
});

const sharedLines = Array.from({ length: 30 }, (_, index) => `line ${String(index + 1).padStart(2, "0")}`);

function sharedFileFixture() {
  const fixture = rustFixture();
  const { tree } = fixture;
  rustGit(tree, "switch", "-q", "main");
  write(tree, "crates/ardia-ui/fields.txt", `${sharedLines.join("\n")}\n`);
  rustGit(tree, "add", "crates/ardia-ui/fields.txt");
  rustGit(tree, "commit", "-q", "-m", "shared fields");
  rustGit(tree, "push", "-q", "origin", "main");
  rustGit(tree, "switch", "-q", "topic");
  rustGit(tree, "merge", "-q", "--ff-only", "main");
  return fixture;
}

function editLine(directory, number, text) {
  const file = join(directory, "crates", "ardia-ui", "fields.txt");
  const lines = readFileSync(file, "utf8").split("\n");
  lines[number - 1] = text;
  writeFileSync(file, lines.join("\n"));
}

function mainEditsSharedLine(fixture, number, text) {
  if (!existsSync(fixture.other)) execFileSync("git", ["clone", "-q", fixture.origin, fixture.other], { env: quietEnv() });
  rustGit(fixture.other, "pull", "-q", "--ff-only");
  editLine(fixture.other, number, text);
  rustGit(fixture.other, "commit", "-q", "-am", `main edits line ${number}`);
  rustGit(fixture.other, "push", "-q", "origin", "HEAD:main");
  rustGit(fixture.tree, "fetch", "-q", "origin");
}

test("merging a main that edited elsewhere in a file the branch changed keeps the record", () => {
  const fixture = sharedFileFixture();
  const { tree } = fixture;
  editLine(tree, 3, "line 03 changed on the branch");
  rustGit(tree, "commit", "-q", "-am", "branch edits line 3");
  passingChecks(tree);
  mainEditsSharedLine(fixture, 25, "line 25 changed on main");
  rustGit(tree, "merge", "-q", "--no-edit", "origin/main");
  assert.equal(push(tree), "allowed");
  rustGit(tree, "reset", "-q", "--hard", "HEAD~1");
  rustGit(tree, "rebase", "-q", "origin/main");
  assert.equal(push(tree), "allowed");
});

test("only the checked edit replayed onto main counts: a moved or whitespace edit, or main in its context, needs a new run", () => {
  const branchEditsLine3 = () => {
    const fixture = sharedFileFixture();
    editLine(fixture.tree, 3, "line 03 changed on the branch");
    rustGit(fixture.tree, "commit", "-q", "-am", "branch edits line 3");
    passingChecks(fixture.tree);
    return fixture;
  };

  const nearby = branchEditsLine3();
  mainEditsSharedLine(nearby, 5, "line 05 changed on main");
  rustGit(nearby.tree, "merge", "-q", "--no-edit", "origin/main");
  assert.equal(push(nearby.tree), "blocked", "main's edit inside the checked edit's three lines of context");

  const outside = branchEditsLine3();
  mainEditsSharedLine(outside, 8, "line 08 changed on main");
  rustGit(outside.tree, "merge", "-q", "--no-edit", "origin/main");
  assert.equal(push(outside.tree), "allowed", "main's edit outside the checked edit's context replays");

  const whitespace = branchEditsLine3();
  editLine(whitespace.tree, 3, "line 03  changed on the branch");
  rustGit(whitespace.tree, "commit", "-q", "-am", "only whitespace changes");
  assert.equal(push(whitespace.tree), "blocked", "a whitespace-only edit of the checked line");

  const moved = branchEditsLine3();
  editLine(moved.tree, 3, "line 03");
  editLine(moved.tree, 20, "line 03 changed on the branch");
  rustGit(moved.tree, "commit", "-q", "-am", "the same edit, somewhere else");
  assert.equal(push(moved.tree), "blocked", "the same edit moved, with main standing still");

  const movedAfterMerge = branchEditsLine3();
  mainEditsSharedLine(movedAfterMerge, 25, "line 25 changed on main");
  rustGit(movedAfterMerge.tree, "merge", "-q", "--no-edit", "origin/main");
  editLine(movedAfterMerge.tree, 3, "line 03");
  editLine(movedAfterMerge.tree, 10, "line 03 changed on the branch");
  rustGit(movedAfterMerge.tree, "commit", "-q", "-am", "the same edit, moved after the merge");
  assert.equal(push(movedAfterMerge.tree), "blocked", "the same edit moved, with main moved too");
  assert.match(blockMessage(movedAfterMerge.tree), /different set of Rust changes/);
});

test("a CI lookup GitHub drops once is retried, and one it keeps dropping says so", () => {
  const flaky = githubFixtureWithCiRun();
  assert.equal(pushWithGh(flaky, { FAKE_GH_GRAPHQL: "1", FAKE_GH_FLAKY: "1" }), "allowed");
  assert.equal(ghCalls(flaky).split("\n").filter((line) => line.startsWith("api graphql")).length, 2);

  const down = githubFixtureWithCiRun();
  assert.equal(pushWithGh(down, { FAKE_GH_DOWN: "1" }), "blocked");
  const message = blockMessageWithGh(down, { FAKE_GH_DOWN: "1" });
  assert.match(message, /couldn't reach GitHub to confirm the CI runs recorded in gpui-checks-ci, even after one retry \(HTTP 502: Bad Gateway/);
  assert.doesNotMatch(message, /no passing gpui-checks run is recorded/);
});

test("a dropped lookup is reported only while it leaves the push uncovered, and only for this check", () => {
  const stale = githubFixtureWithCiRun();
  passingChecks(stale.tree);
  commitFile(stale.tree, "crates/ardia-ui/src/lib.rs", "pub fn after_the_local_run() {}\n");
  const message = blockMessageWithGh(stale, { FAKE_GH_DOWN: "1" });
  assert.match(message, /couldn't reach GitHub .* even after one retry \(HTTP 502: Bad Gateway/);

  const answeredByRest = githubFixtureWithCiRun({ conclusion: "failure" });
  const answered = blockMessageWithGh(answeredByRest, { FAKE_GH_GRAPHQL_DOWN: "1" });
  assert.doesNotMatch(answered, /couldn't reach GitHub/);
  assert.match(answered, /no passing gpui-checks run is recorded/);
});

test("a deletion never stands in for a checked empty file, or the other way round", () => {
  const fixture = sharedFileFixture();
  const { tree } = fixture;
  writeFileSync(join(tree, "crates", "ardia-ui", "fields.txt"), "");
  rustGit(tree, "commit", "-q", "-am", "branch empties the shared file");
  passingChecks(tree);
  rustGit(tree, "rm", "-q", "crates/ardia-ui/fields.txt");
  rustGit(tree, "commit", "-q", "-m", "branch deletes it instead");
  mainMovesOn(fixture, "deletion_main");
  rustGit(tree, "merge", "-q", "--no-edit", "origin/main");
  assert.equal(push(tree), "blocked");
});

function stackedFixture() {
  const fixture = rustFixture();
  const { base, tree } = fixture;
  rustGit(tree, "switch", "-q", "-c", "stack-base", "origin/main");
  commitFile(tree, "crates/ardia-state/src/lib.rs", "pub fn base_change() {}\n");
  passingChecks(tree);
  return { ...fixture, layer: join(base, "layer") };
}

function pushBase(fixture, extraEnv = {}) {
  assert.equal(push(fixture.tree, "git push -u origin stack-base", { extraEnv }), "allowed");
  rustGit(fixture.tree, "push", "-q", "-u", "origin", "stack-base");
}

function startLayer(fixture, stackedOn = "stack-base") {
  rustGit(fixture.tree, "worktree", "add", "-q", "-b", "layer", fixture.layer, "origin/stack-base");
  if (stackedOn) rustGit(fixture.layer, "config", "branch.layer.ardiaBase", stackedOn);
  commitFile(fixture.layer, "crates/ardia-ui/src/lib.rs", "pub fn layer_change() {}\n");
}

const recordedBase = (directory) => readFileSync(markerOf(directory), "utf8").match(/^base (\S+)$/m)[1];

function prePushStatus(directory, localRef) {
  const head = rustGit(directory, "rev-parse", "HEAD");
  return spawnSync("python3", [guardOf(shared), "--pre-push", "origin"], {
    cwd: directory,
    input: `${localRef} ${head} refs/heads/layer ${"0".repeat(40)}\n`,
    encoding: "utf8",
    env: quietEnv(),
  }).status;
}

test("a stacked branch is measured against its base branch once the base tip's run is recorded", () => {
  const fixture = stackedFixture();
  const { tree, layer } = fixture;
  pushBase(fixture);
  startLayer(fixture);
  const result = passingChecks(layer);
  assert.match(result.stdout, /touched crates: ardia-ui\n/);
  assert.match(result.stderr, /measuring against origin\/stack-base/);
  assert.equal(recordedBase(layer), rustGit(layer, "rev-parse", "origin/stack-base"));
  assert.equal(push(layer), "allowed", blockMessage(layer));
  commitFile(tree, "crates/ardia-state/src/lib.rs", "pub fn base_moves_on() {}\n");
  passingChecks(tree);
  pushBase(fixture);
  rustGit(layer, "fetch", "-q", "origin");
  rustGit(layer, "merge", "-q", "--no-edit", "origin/stack-base");
  assert.equal(push(layer), "allowed", blockMessage(layer));
  assert.equal(push(layer, "git push origin layer:refs/heads/layer"), "allowed");
  assert.equal(prePushStatus(layer, "refs/heads/layer"), 0);
  assert.equal(prePushStatus(layer, rustGit(layer, "rev-parse", "HEAD")), 1);
  commitFile(layer, "crates/ardia-ui/src/lib.rs", "pub fn layer_follow_up() {}\n");
  assert.equal(push(layer), "blocked");
  const message = blockMessage(layer);
  assert.match(message, /merge base with origin\/stack-base \(this branch's stacked base\) \(crates\/ardia-ui\/src\/lib\.rs\)/);
  assert.doesNotMatch(message, /ardia-state/);
  passingChecks(layer);
  assert.equal(push(layer), "allowed", blockMessage(layer));
  rustGit(layer, "config", "--unset", "branch.layer.ardiaBase");
  assert.equal(push(layer), "blocked");
  assert.match(blockMessage(layer), /git config branch\.layer\.ardiaBase <base branch>/);
});

test("a stacked base missing from origin falls back to origin/main and says why", () => {
  const fixture = stackedFixture();
  const { layer } = fixture;
  pushBase(fixture);
  startLayer(fixture, "gone");
  assert.equal(push(layer), "blocked");
  const message = blockMessage(layer);
  assert.match(message, /merge base with origin\/main \(/);
  assert.match(message, /measured against origin\/main because branch\.layer\.ardiaBase names gone, but origin\/gone does not exist here/);
  assert.match(message, /crates\/ardia-state\/src\/lib\.rs/);
  const result = passingChecks(layer);
  assert.match(result.stderr, /origin\/gone does not exist/);
  assert.match(result.stdout, /touched crates: ardia-state ardia-ui\n/);
  assert.equal(push(layer), "allowed", blockMessage(layer));
});

test("a stacked base whose tip has no run recorded here falls back to origin/main", () => {
  const fixture = stackedFixture();
  const { tree, layer } = fixture;
  rustGit(tree, "push", "-q", "-u", "origin", "stack-base");
  rustGit(tree, "fetch", "-q", "origin");
  startLayer(fixture);
  assert.equal(push(layer), "blocked");
  assert.match(blockMessage(layer), /origin\/stack-base at [0-9a-f]{10}, where this commit meets it, has no passing gpui-checks run this Mac can confirm/);
  commitFile(tree, "crates/ardia-state/src/lib.rs", "pub fn skipped_base() {}\n");
  pushBase(fixture, { ARDIA_SKIP_PUSH_CHECKS: "1" });
  rustGit(layer, "fetch", "-q", "origin");
  rustGit(layer, "merge", "-q", "--no-edit", "origin/stack-base");
  const result = passingChecks(layer);
  assert.match(result.stderr, /measuring against origin\/main: .*has no passing gpui-checks run/);
  assert.match(result.stdout, /touched crates: ardia-state ardia-ui\n/);
  assert.equal(recordedBase(layer), rustGit(layer, "merge-base", "origin/main", "HEAD"));
  assert.equal(push(layer), "allowed", blockMessage(layer));
});

test("a plain branch built on another branch is still measured against origin/main", () => {
  const fixture = stackedFixture();
  const { layer } = fixture;
  pushBase(fixture);
  startLayer(fixture, null);
  passingChecks(layer, ["--crates", "ardia-ui", "fmt", "clippy", "test"]);
  assert.equal(push(layer), "blocked");
  const message = blockMessage(layer);
  assert.match(message, /merge base with origin\/main \(/);
  assert.match(message, /git config branch\.layer\.ardiaBase <base branch>/);
  const result = passingChecks(layer);
  assert.doesNotMatch(result.stderr, /measuring against/);
  assert.match(result.stdout, /touched crates: ardia-state ardia-ui\n/);
  assert.equal(push(layer), "allowed", blockMessage(layer));
});

test("a stacked branch whose base was squash-merged into main keeps its record after merging main", () => {
  const fixture = stackedFixture();
  const { origin, other, layer } = fixture;
  pushBase(fixture);
  startLayer(fixture);
  passingChecks(layer);
  execFileSync("git", ["clone", "-q", origin, other], { env: quietEnv() });
  rustGit(other, "merge", "--squash", "-q", "origin/stack-base");
  rustGit(other, "commit", "-q", "-m", "squash stack-base");
  commitFile(other, "third_party/gpui/src/lib.rs", "pub fn after_squash() {}\n");
  commitFile(other, "Cargo.lock", "# after squash\n");
  rustGit(other, "push", "-q", "origin", "HEAD:main");
  rustGit(layer, "fetch", "-q", "origin");
  rustGit(layer, "merge", "-q", "--no-edit", "origin/main");
  assert.equal(push(layer), "allowed", blockMessage(layer));
  rustGit(other, "push", "-q", "origin", "--delete", "stack-base");
  rustGit(layer, "fetch", "-q", "--prune", "origin");
  assert.equal(push(layer), "allowed", blockMessage(layer));
  commitFile(layer, "crates/ardia-ui/src/lib.rs", "pub fn after_base_merged() {}\n");
  assert.equal(push(layer), "blocked");
  const message = blockMessage(layer);
  assert.match(message, /merge base with origin\/main \(crates\/ardia-ui\/src\/lib\.rs\)/);
  assert.match(message, /origin\/stack-base does not exist here/);
});

test("a stacked base confirmed by this checkout's own record stays confirmed after the layer's run replaces it", () => {
  const fixture = stackedFixture();
  const { tree } = fixture;
  rustGit(tree, "push", "-q", "-u", "origin", "stack-base");
  rustGit(tree, "switch", "-q", "-c", "layer", "origin/stack-base");
  rustGit(tree, "config", "branch.layer.ardiaBase", "stack-base");
  commitFile(tree, "crates/ardia-ui/src/lib.rs", "pub fn same_checkout_layer() {}\n");
  const result = passingChecks(tree);
  assert.match(result.stderr, /measuring against origin\/stack-base/);
  assert.match(result.stdout, /touched crates: ardia-ui\n/);
  assert.equal(push(tree), "allowed", blockMessage(tree));
});

test("a record made on top of a base the pushed commit lacks does not count, stacked or not", () => {
  const fixture = stackedFixture();
  const { tree, layer } = fixture;
  pushBase(fixture);
  startLayer(fixture);
  commitFile(tree, "crates/ardia-state/src/lib.rs", "pub fn api_the_layer_calls() {}\n");
  passingChecks(tree);
  pushBase(fixture);
  rustGit(layer, "fetch", "-q", "origin");
  rustGit(layer, "merge", "-q", "--no-edit", "origin/stack-base");
  passingChecks(layer);
  assert.equal(push(layer), "allowed", blockMessage(layer));
  rustGit(layer, "reset", "-q", "--hard", "HEAD~1");
  assert.equal(push(layer), "blocked");
  assert.match(blockMessage(layer), /was made on top of [0-9a-f]{10}, which the pushed commit does not contain/);

  const plain = rustFixture();
  commitFile(plain.tree, "crates/ardia-ui/src/lib.rs", "pub fn plain_branch() {}\n");
  mainMovesOn(plain, "newer_main");
  rustGit(plain.tree, "merge", "-q", "--no-edit", "origin/main");
  passingChecks(plain.tree);
  assert.equal(push(plain.tree), "allowed", blockMessage(plain.tree));
  rustGit(plain.tree, "reset", "-q", "--hard", "HEAD~1");
  assert.equal(push(plain.tree), "blocked");
});

test("a CI run counts only for the command grammar gpui-checks.sh runs, with the last --crates winning", () => {
  const fixture = rustFixture();
  commitFile(fixture.tree, "crates/ardia-ui/src/lib.rs", "pub fn grammar() {}\n");
  const pushed = rustGit(fixture.tree, "rev-parse", "HEAD");
  for (const steps of ["--inputs", "--print-touched", "--help", "fmt clippy test --inputs", "--record"]) {
    ciRun(fixture, pushed, { steps });
    assert.equal(pushWithGh(fixture), "blocked", steps);
  }
  ciRun(fixture, pushed, { crates: "ardia-ui --crates ardia-state", steps: "fmt clippy test" });
  assert.equal(pushWithGh(fixture), "blocked", "the later --crates leaves out the touched crate");
  ciRun(fixture, pushed, { crates: "ardia-state --crates ardia-ui", steps: "fmt clippy test" });
  assert.equal(pushWithGh(fixture), "allowed");
});

test("a replacement ref never hides a commit's Rust change from the guard", () => {
  const { tree } = rustFixture();
  commitFile(tree, "crates/ardia-ui/src/lib.rs", "pub fn hidden_by_replace() {}\n");
  const lookalike = rustGit(tree, "commit-tree", "origin/main^{tree}", "-p", "origin/main", "-m", "no rust here");
  rustGit(tree, "replace", "HEAD", lookalike);
  assert.equal(rustGit(tree, "diff", "--stat", "origin/main", "HEAD"), "");
  assert.equal(push(tree), "blocked");
});

test("the verified list counts only lines made for the same Rust inputs, and an unreadable byte is a miss", () => {
  const fixture = stackedFixture();
  const { tree, layer } = fixture;
  rustGit(tree, "push", "-q", "-u", "origin", "stack-base");
  rustGit(tree, "fetch", "-q", "origin");
  startLayer(fixture);
  const list = join(commonOf(layer), "gpui-checks-verified");
  const base = rustGit(layer, "rev-parse", "origin/stack-base");
  writeFileSync(list, Buffer.concat([Buffer.from(`verified ${base}\nverified ${base} 0000000000000000\n`), Buffer.from([0xff, 0xfe, 0x0a])]));
  assert.equal(push(layer), "blocked");
  assert.match(blockMessage(layer), /has no passing gpui-checks run this Mac can confirm/);
  const result = passingChecks(layer);
  assert.match(result.stdout, /touched crates: ardia-state ardia-ui\n/);
  assert.equal(push(layer), "allowed", blockMessage(layer));
});

test("a CI run started with --crates=list names those crates", () => {
  const fixture = rustFixture();
  commitFile(fixture.tree, "crates/ardia-ui/src/lib.rs", "pub fn equals_form() {}\n");
  const pushed = rustGit(fixture.tree, "rev-parse", "HEAD");
  ciRun(fixture, pushed, { crates: "ardia-ui --crates=ardia-state", steps: "fmt clippy test" });
  assert.equal(pushWithGh(fixture), "blocked");
  ciRun(fixture, pushed, { crates: "ardia-state --crates=ardia-ui", steps: "fmt clippy test" });
  assert.equal(pushWithGh(fixture), "allowed");
});

test("a graft never makes an unchecked stacked base look like part of origin/main", () => {
  const fixture = rustFixture();
  const { tree } = fixture;
  mainMovesOn(fixture, "before_graft");
  rustGit(tree, "switch", "-q", "-c", "unchecked-base", "origin/main~1");
  commitFile(tree, "crates/ardia-state/src/lib.rs", "pub fn never_checked() {}\n");
  rustGit(tree, "push", "-q", "-u", "origin", "unchecked-base");
  const unchecked = rustGit(tree, "rev-parse", "HEAD");
  rustGit(tree, "switch", "-q", "-c", "layer");
  rustGit(tree, "config", "branch.layer.ardiaBase", "unchecked-base");
  commitFile(tree, "crates/ardia-ui/src/lib.rs", "pub fn grafted_layer() {}\n");
  const main = rustGit(tree, "rev-parse", "origin/main");
  write(join(commonOf(tree), "info"), "grafts", `${main} ${rustGit(tree, "rev-parse", "origin/main^")} ${unchecked}\n`);
  const blob = rustGit(tree, "rev-parse", "HEAD:crates/ardia-ui/src/lib.rs");
  writeFileSync(markerOf(tree), `head ${rustGit(tree, "rev-parse", "HEAD")}\nsteps fmt clippy test\ntested ardia-ui\nbase ${unchecked}\nchange ${blob} crates/ardia-ui/src/lib.rs\n`);
  assert.equal(push(tree), "blocked");
});

test("every gpui-checks step the guard names is one gpui-checks.sh runs", () => {
  const checksSource = readFileSync(join(dirname(source), "..", "gpui-checks.sh"), "utf8");
  const dispatch = checksSource.match(/^  case "\$step" in\n([\s\S]*?)^  esac$/m);
  assert.ok(dispatch, "gpui-checks.sh dispatches its steps in a case on $step");
  const accepted = new Set([...dispatch[1].matchAll(/^    ([a-z][a-z |]*)\)/gm)].flatMap((arm) => arm[1].split("|").map((name) => name.trim())));
  assert.ok(accepted.has("clippy") && accepted.has("test"), [...accepted].join(" "));
  const guardSource = readFileSync(source, "utf8");
  const advised = guardSource.match(/^CHECK_COMMAND = "scripts\/gpui-checks\.sh ((?:--\S+ )*)([^"]+)"$/m);
  assert.ok(advised, "guard-git names CHECK_COMMAND");
  const ciSteps = guardSource.match(/^CI_STEPS = \(([^)]*)\)$/m);
  assert.ok(ciSteps, "guard-git names CI_STEPS");
  const named = [...advised[2].split(/\s+/), ...[...ciSteps[1].matchAll(/"([^"]+)"/g)].map((step) => step[1])];
  assert.deepEqual(named.filter((step) => !accepted.has(step)), []);
});

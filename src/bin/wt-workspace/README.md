# wt-workspace

```powershell
# Windows
cargo build --features git-wt --bin git-wt --bin wt-workspace
```

```sh
# Unix: the companion is `wt`
cargo build --bin wt --bin wt-workspace
```

Build this fork, then add the build directory to this shell's PATH. `git-wt workspace` on
Windows or `wt workspace` on Unix dispatches to it after aliases. No global install is
required. The companion is looked up beside `wt-workspace`, so keep both binaries in one
directory.

Give each agent its own workspace and its own build state:

```powershell
cd F:\repo
wt-workspace create feature-x -- omp
wt-workspace create feature-y -- claude
wt-workspace create feature-z -- codex
```

Each branch starts at HEAD, the agent runs inside it with a private `target/` and
`.venv/`, and without `--` the command prints a JSON object containing the path.

To try reusing dependencies, warm the cache once from a trusted debug build of the Cargo
workspace root, then restore from it:

```powershell
cd F:\repo
cargo test --no-run --locked
wt-workspace warm
wt-workspace create feature-second --reuse cargo -- omp
```

`warm` reads the existing debug build (it never builds) and publishes the external
libraries and fingerprints; `--reuse cargo` clones that `target/` into the new workspace.
The cache defaults to 10 GiB. For JavaScript or Python projects, `--reuse pnpm` and
`--reuse uv` run an offline install from the workspace lockfile instead.

Other backends, if you already run them:

```powershell
wt-workspace create feature-x --backend layerfs --project store-abc/proj-1
wt-workspace create feature-x --backend external --provider F:\tools\provider.exe
```

`--backend ovnfs` requires `--allow-ignored`. It forks at `--rev HEAD` and still inherits the current checkout's
ignored files, so an ignored `.env` or secret comes along — treat that workspace as
carrying them. LayerFS needs an explicit store/project that is independent of Git, and
its mount path must be visible on the machine running the agent. An external provider is
trusted code: it receives `create NAME` and must return JSON
`{"path": "<absolute directory>"}`. There is no fallback backend.

Inspect and prune:

```powershell
wt-workspace status                 # cache generations, sizes, budget
wt-workspace doctor                 # cache paths and reflink support
wt-workspace clean --dry-run        # preview, including native worktrees
wt-workspace clean --key $key       # $key is a generation from `status`
```

Run the command from inside a Git worktree; the cache lives in the repository's common
Git directory, so every worktree of that clone shares it.

## Caveats

- Restores cover host debug external libraries only. Release builds, cross targets, and
  the crate's own output still rebuild.
- `warm` and the Cargo restore are reflink-only: on a filesystem without reflinks they
  fail instead of silently copying bytes.
- `target/` must be absent, untracked, and ignored; pnpm and uv need standalone projects
  with their lockfiles and refuse workspace members.
- `warm` needs a build that already exists at the Cargo workspace root, fails while Cargo
  holds the build lock, and fails if publishing would exceed the budget.
- `clean` only deletes verified cache generations; no worktree or running workspace is
  ever removed, and native pruning stays a preview.

## Portable Windows and optional callers

Extract the Windows ZIP into its own directory and put that directory on PATH.
Keep both executables together. Run git wt workspace create --help to check the
installation. Git is required; no service, provider, agent or CI account is needed.

With a program after --, stdout belongs to the child and its exit status reaches
the caller. Workspace metadata goes to stderr before dependency preparation.
To get JSON on stdout, omit the program and check the exit status before parsing:

    $json = wt-workspace create feature-review
    if ($LASTEXITCODE -ne 0) { throw 'Workspace creation failed' }
    $ws = $json | ConvertFrom-Json
    git -C $ws.path status --short --branch

Only if Orca already tracks that path, a caller can open an OMP terminal there.
The path selector does not register new directories:

    orca terminal create --worktree "path:$($ws.path)" --command "omp" --json

### Optional CI smoke job

Copy native-workspace.yaml beside this README to the caller repository's
.github/workflows/ or .gitea/workflows/ directory. Set runs-on to a trusted
Windows runner label with Git, PowerShell 7 and both executables on its service
PATH. Trigger manually on trusted revisions only. The job checks HEAD isolation
and removes its generated clean worktree and merged branch without force.

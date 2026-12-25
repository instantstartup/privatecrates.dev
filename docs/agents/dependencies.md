# Dependencies from a lane

A lane's shell runs git and `cargo fmt` only. It can't reach crates.io or run pnpm, but a check step can: keel runs
any argument list as a step, from the repository's root, and hands back the files a step `yields` into the checkout.
So commit a temporary `[[keel.steps.generate]]` step to `instantstartup.toml`, run it with `lane_check`, target
`"generate"`, packages `[]` and head at that commit, and read what it yields. The step never lands: it leaves
`instantstartup.toml` in the same commit that brings in its result.

## Look up crates

```toml
[[keel.steps.generate]]
run = ["sh", "scripts/crates-info.sh", "crates-info.txt", "<crate>", "<crate>"]
builds = "nothing"
yields = ["crates-info.txt"]
```

`crates-info.txt` then holds, for each crate, its newest version and that version's `rust-version`, features and
dependencies (a `+` marks one a default build pulls in). Read it, delete it, and remove the step in a commit of its
own. Never commit `crates-info.txt`. This recipe has been run: it answers in seconds.

## Update a pnpm lock

Steps run from the repository's root, so each `cd`s into the package (`website` here, or `status`) and sets the
environment `scripts/pnpm.sh` uses. To see what is outdated first:

```toml
[[keel.steps.generate]]
run = [
  "sh", "-c",
  "cd website && export COREPACK_ENABLE_DOWNLOAD_PROMPT=0 COREPACK_HOME=$HOME/.npm/_corepack && corepack pnpm install --frozen-lockfile --ignore-scripts --store-dir $HOME/.npm/_pnpm > /dev/null && corepack pnpm outdated > ../pnpm-outdated.txt 2>&1; echo exit=$? >> ../pnpm-outdated.txt",
]
builds = "nothing"
yields = ["pnpm-outdated.txt"]
```

This probe has been run: pnpm reaches the registry from a check. `exit=1` means something is outdated.

Then, for a package that `website/package.json` names itself:

```toml
[[keel.steps.generate]]
run = [
  "sh", "-c",
  "cd website && export COREPACK_ENABLE_DOWNLOAD_PROMPT=0 COREPACK_HOME=$HOME/.npm/_corepack && corepack pnpm update --lockfile-only --ignore-scripts --no-save --store-dir $HOME/.npm/_pnpm <package>",
]
builds = "nothing"
yields = ["website/pnpm-lock.yaml"]
```

Read the lock's diff: only that package, and what it needs, may move. Commit the lock with the step removed. For a
package the project doesn't name, when the update leaves it where it was: commit an `overrides` entry with the wanted
version in `package.json` first, then run `corepack pnpm install --lockfile-only --ignore-scripts` the same way.

When an update makes `pnpm run lint` fail on formatting, the same kind of step installs as the probe does, runs
`corepack pnpm exec prettier --write .` and yields the files it formats, named one by one. The prettier step has been
run (on one named file, which it wrote back): it is also the way to fix any `prettier --check` failure in `website`.
The update and overrides steps have not been run yet: the first lane to run one notes here that it works.

pnpm itself is pinned by `packageManager` in each `package.json`, as `pnpm@<version>+sha512.<hex>`; corepack refuses
a download whose hash differs. Bump the version and the hash together, in `website` and `status` alike: the hex is
the npm registry's `dist.integrity` for that version (`npm view pnpm@<version> dist.integrity`), base64 decoded to
hex.

The repository is public: the step, the commits and the pull request name the package and versions, not why.

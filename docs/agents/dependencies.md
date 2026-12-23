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
dependencies. Read it, then remove the step in a commit of its own. Never commit `crates-info.txt`.

## Update a pnpm lock

For a package that `website/package.json` names itself (use `status` for `status/`):

```toml
[[keel.steps.generate]]
run = [
  "sh", "-c",
  "cd website && COREPACK_ENABLE_DOWNLOAD_PROMPT=0 corepack pnpm update --lockfile-only --ignore-scripts --no-save <package>",
]
builds = "nothing"
yields = ["website/pnpm-lock.yaml"]
```

Read the lock's diff: only that package, and what it needs, may move. Commit the lock with the step removed.

For a package the project doesn't name, when the update leaves it where it was: commit an `overrides` entry with the
wanted version in `package.json` first, then run `corepack pnpm install --lockfile-only --ignore-scripts` the same way.

When an update makes `pnpm run lint` fail on formatting, the same kind of step runs
`cd website && corepack pnpm exec prettier --write .` and yields the files it formats, named one by one.

To see what is outdated first, a step can write `corepack pnpm outdated` to a file it yields:
`"cd website && corepack pnpm outdated > ../pnpm-outdated.txt; echo exit=$? >> ../pnpm-outdated.txt"`.

The repository is public: the step, the commits and the pull request name the package and its versions, nothing
about why it moves.

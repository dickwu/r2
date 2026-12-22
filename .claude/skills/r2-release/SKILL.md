---
name: r2-release
description: >
  Publish a new release of the R2 Client desktop app, from pre-flight checks to the
  published GitHub Release, website changelog, and Homebrew cask. Use when the user asks
  to "publish a release", "cut a release", "bump the version", "release a new version",
  "发布", "发版", "check ci" after changes are committed, or "write release notes" /
  "publish release notes". Also use it when a release run failed, hangs, or left a draft
  release behind.
---

# R2 Client Release Workflow

1. Get CI green on `main`
2. Write the release notes in r2-home
3. Run `./publish.sh`, which tags the version and starts the Release workflow
4. Wait for the draft release it builds
5. Check the draft, then publish it
6. Finish the website entry and confirm the follow-up jobs

Installed apps are offered the update as soon as the draft is published, so do every check
before step 5.

Plan for about two hours, nearly all of it waiting: CI on `main` usually takes 35–60 minutes and
the Release run about an hour, each longer with reruns. Start the waits in the background and
continue when they finish.

If the user only wants to know how CI is doing, use the commands in step 1 and stop there.

## 1. Get CI green on `main`

The Release workflow builds the tagged commit without running any tests, and the commit
that `publish.sh` pushes cancels a CI run still in progress on `main`. Tag only after CI has
passed on the commit you are releasing.

```bash
git fetch origin && git status --short --branch      # on main, level with origin/main
git log --oneline "$(git describe --tags --abbrev=0)"..HEAD
grep -c 'patch.unused' src-tauri/Cargo.lock          # must print 0
```

- **Uncommitted changes**: `publish.sh` refuses a dirty tree, so commit them first. Read the
  diff before you do. Dependency updates normally belong in the release; ask about anything
  that looks unfinished.
- **`patch.unused` found**: turso moved without its patch, and the Windows build will fail.
  Fix it as `src-tauri/patches/README.md` describes.
- **Gates**: run the ones in CLAUDE.md under "CI & Releases", then push and wait for CI.
- **Windows**: if `src-tauri/**` changed since the last tag, also dispatch the native Windows
  tests (about 20 minutes) and tag only after they pass. CI only compiles them, and the Release
  workflow does not look at them.

```bash
gh run list --commit "$(git rev-parse HEAD)"
gh run watch <run-id> --exit-status --interval 60
gh workflow run windows-native.yml --ref main
```

## 2. Write the release notes in r2-home

One entry per version in `data/releases.json` of r2-home
(`/Users/lifefarmer/opensource/r2-home`, or `$R2_HOME_DIR`) feeds the website changelog, the
feed the app reads (`https://r2.lifefarmer.ca/releases.json`), the GitHub Release body, and
the `notes` in `latest.json`, the updater's fallback.

Others push to r2-home too, so run `git pull --ff-only` there first. Then add the entry at the
top of the list, as a draft without a date. The website hides drafts but the feed carries them,
so the update dialog has its notes the moment the release is out.

```json
{
  "version": "0.3.18",
  "date": null,
  "draft": true,
  "title": "Short headline in sentence case",
  "summary": "One or two plain sentences for the changelog card.",
  "notes": {
    "new": ["What someone can now do."],
    "improved": ["What works better."],
    "fixed": ["What was broken and now works."]
  }
}
```

Work from the commits since the last tag, and take version numbers from the diff of
`package.json` and `src-tauri/Cargo.lock`. Write for users: what changed for them, one line
each, no commit prefixes, in the first person like the latest entries. Leave out empty groups
and changes nobody using the app would notice.

```bash
# in r2-home
npm run build && npm run check
git add data public && git commit -m "docs: draft <version> release notes" && git push

# in r2: preview the GitHub Release body
bun scripts/release-notes.ts <version>
```

Pushing r2-home's `main` deploys the website.

## 3. Run `publish.sh`

The two macOS builds run on a MacBook, so first check that its runner is online:

```bash
gh api repos/dickwu/r2/actions/runners --jq '.runners[] | [.name, .status] | @tsv'
```

Use `patch` unless the user asked for something else:

```bash
./publish.sh patch        # or minor, major, x.y.z; no argument prints the current version
```

It checks for a clean tree and the r2-home entry, sets the version in `package.json`,
`tauri.conf.json`, `Cargo.toml` and `Cargo.lock`, commits, tags `v<version>`, and pushes both.
It does not check the branch, so run it on `main`. Leave all of these steps to the script.

## 4. Wait for the draft release

Start this in the background as soon as `publish.sh` is done. It prints the run id, and ends when
every job has succeeded or as soon as one fails or hangs:

```bash
caffeinate -i .claude/skills/r2-release/scripts/follow-release.sh v<version>
```

The jobs run one at a time: macOS arm64, macOS x64, Windows, Ubuntu. If the runner is the Mac
you are working on (`~/actions-runner-r2` exists), then until both macOS jobs are done, about 20
minutes:

- Hold off heavy local builds.
- `gh` has no token, because the jobs replace the keychain search list and put it back at the
  end. Wait instead of logging in again. Without a token GitHub answers only 60 requests an hour
  for the whole connection, so leave the polling to the script.

About three releases in ten have needed a rerun; see "When something goes wrong".

## 5. Check the draft, then publish it

```bash
gh release view v<version> --json isDraft,assets --jq '[.isDraft, (.assets | length)] | @tsv'
gh release download v<version> --pattern latest.json --output - | jq -r '.platforms | keys[]'
```

Expect a draft with 17 assets, and `darwin-aarch64`, `darwin-x86_64`, `linux-x86_64` and
`windows-x86_64` among the platforms. A platform missing there gets no update, and the
Homebrew job records a checksum for whatever it downloads, even an error page.

```bash
# writes the release body and the latest.json notes, then publishes the draft
bun scripts/release-notes.ts <version> --apply --publish
```

It warns that the entry "is still marked draft". That is expected at this point.

## 6. Finish

1. In r2-home, run `git pull --ff-only` again, set `"date"` to the day the release was published,
   in UTC-5 (`gh release view v<version> --repo dickwu/r2 --json publishedAt`), and remove
   `"draft"`. Then run `npm run build && npm run check`, commit as `releases: <version> is out`,
   and push.
2. Confirm the rest:

```bash
gh run list --workflow homebrew.yml --limit 1        # updates the cask in dickwu/homebrew-tap
curl -s https://r2.lifefarmer.ca/releases.json | jq -r .latest    # allow a few minutes
gh run list --workflow ci.yml --branch main --limit 1
```

Report the version and release URL (`https://github.com/dickwu/r2/releases/tag/v<version>`),
how long the Release run took, any reruns and why, and the state of the Homebrew cask, the
website, and CI.

## When something goes wrong

- **CI's macOS jobs end as cancelled without running a step**: GitHub had no free machine for
  them. Rerun them with `gh run rerun <run-id> --failed`, more than once if needed: a try can
  take 20 minutes, and 0.3.33 needed four. The Release workflow has its own MacBook.
- **A release job failed for a reason outside the code, or hangs** (Ubuntu's `apt` step and the
  macOS jobs have both done this): cancel the run unless it has already ended, wait until it has,
  rerun only what did not finish, and start the script from step 4 again. Finished platforms
  keep their assets.

  ```bash
  gh run cancel <run-id>
  gh run rerun <run-id> --failed
  ```

  Do not rerun all jobs. The workflow looks its release up by tag, which does not find drafts,
  so it would create a second one.

  While a macOS job is running on the Mac you are working on, `gh` has no token for either
  command. Let the job finish first, or, if it hangs, ask the user to cancel the run on its web
  page.

- **The macOS jobs stay queued**: the runner is offline. They start by themselves once the
  MacBook is awake and the runner service is up (`cd ~/actions-runner-r2 && ./svc.sh start`).
- **The code needs a fix after tagging**: leave the tag where it is and release the next patch
  version, as 0.3.25 did after 0.3.24. Cancel the run, delete the draft with
  `gh release delete v<version>`, change the version of the r2-home entry, and go back to
  step 1.
- **The notes are wrong after publishing**: edit the entry in r2-home, build, push, and rerun
  `bun scripts/release-notes.ts <version> --apply`.
- **The Homebrew cask was not updated**: `gh workflow run homebrew.yml -f tag=v<version>`.

<!-- ../r2-release.skill is a zip of this folder. After editing, repack it from .claude/skills:
     rm r2-release.skill && zip -rX r2-release.skill r2-release -->

# Publishing plugins as images, and adding them from the catalogue

Status: Being built. Each phase says what is **built** and what still
**waits**, and for what.

## 1. Goal

Someone who writes a plugin can publish it and have others add it without
asking anyone:

1. Write the plugin (TypeScript or Rust SDK).
2. Push a version tag; a workflow publishes a public image on `ghcr.io`.
3. Share one line: `temps plugin add --image ghcr.io/<owner>/<plugin>@sha256:…`.

Listing in the catalogue is an optional fourth step. A listed plugin shows a
one-step **Add** in Settings > Plugins, and Add deploys exactly the image the
listing names. Agent Board is the first plugin listed that way.

## 2. Where things stand

| Piece | Today | Gap |
|---|---|---|
| Temps server and console | A plugin runs as a service. `temps plugin add --image` and **Add plugin** deploy an image and add it in one step. The catalogue parser accepts version 2 listings with a digest-pinned `image` and shows Add for them. On `main`, not yet in a release. | None for the core flow. |
| Catalogue (`gotempsh/plugins`, `registry/`) | Version 1. Lists TypeScript plugins by repository only, reads `package.json`, compiles the entrypoint with Bun. No listing carries an image. | Cannot name an image; cannot list a plugin without `package.json`. |
| Template (`gotempsh/temps-plugin-template`) | A branch adds a `Dockerfile` and a workflow that publishes to `ghcr.io` on a tag and prints the add command. Not merged; `main` is still the compiled-binary shape. | Merge it; drop the native `platforms`. |
| CLI authoring commands | `plugin init` scaffolds a TypeScript project with native `platforms` and no `Dockerfile`; there is no Rust scaffold. `plugin build` compiles native executables. `plugin publish` publishes them as npm packages for review. | Point authors at the image flow, in both SDKs. |
| Guides | The SDK reference describes adding from an image. The plugin skill's publishing guide covers only the repository flow and sends Rust authors away. | One guide for the three steps. |
| Agent Board | Rust crate. Service support (`Dockerfile`) exists only locally. No published image. | Publish an image; add catalogue metadata. |
| Published SDKs | `@temps-sdk/plugin` and the `temps-plugin-sdk` crate are at `0.1.0-beta.65`, cut the day before plugins became services. Neither has the service runtime. | Release `0.1.0-beta.66`. Everything an author installs depends on it. |

## 3. Changes

### Phase 0: Release the SDKs (**started**)

Repository: this one.

- A libraries-only release, `libraries/v0.1.0-beta.66`: the SDKs and the CLI,
  no server build. The repository already has this path: run the SDK release
  preparation for that tag, merge the pull request it opens, then tag the
  merge commit with `scripts/release.sh --libraries`.
- It publishes `@temps-sdk/plugin` and the `temps-plugin-sdk` crate with the
  service runtime, and the CLI as it is on `main` at the tag. The CLI of
  Phase 3 is in it only if Phase 3 has merged by then; otherwise it ships
  with the next libraries release, and until then `temps plugin init` writes
  the older project.
- **Started**: its version-bump pull request is open (#2142). Nothing is
  published until that merges and the tag is pushed.
- Until it exists, a project from the template or from `temps plugin init`
  cannot install its SDK: the template's lockfile, its `docker build` and the
  first published images all wait for it.

### Phase 1: Template is the reference for authors

Repository: `gotempsh/temps-plugin-template`.

- Merge the service branch: `Dockerfile`, the tag-triggered image workflow
  (multi-arch, actions pinned by commit, prints
  `temps plugin add --image <image>@<digest>`), and the release check that the
  tag matches the version.
- Bring the branch in line with the SDK as merged. It was written against an
  earlier draft, in which the secret came from the deployment token; the
  merged SDK is given `TEMPS_PLUGIN_SECRET` per deployment.
- Depend on `@temps-sdk/plugin` `0.1.0-beta.66`, and let the template's own
  repository release without the "identity customized" check, so it can
  publish its own image.
- **Built** and pushed to the template's pull request. Its checks stay red
  until `0.1.0-beta.66` is on npm and the lockfile is refreshed.
- Make the workflow summary also print the two lines a catalogue listing needs
  (`image`, `commit`), and say that a new `ghcr.io` package starts private and
  must be made public once.
- Remove `temps.platforms` and the native build script from the template; keep
  what `temps plugin dev` needs to run the plugin locally.
- Rewrite the README around the three steps in §1.
- Tag a release so the template itself has a public image. It becomes the first
  real image listing (Phase 2), before Agent Board.

### Phase 2: The catalogue can name an image (**built**)

Repository: `gotempsh/plugins`, branch `feat/list-image-plugins`.

- A listing may add `image` and `commit` (both or neither). `image` is a
  public image in any registry, written with its registry's host
  (`ghcr.io/…`, `docker.io/…`, `registry.example.com/…`) and named by its
  `sha256` digest. A tag may be written for readers, but a tag alone is
  refused: it can be moved to other content after the listing was reviewed.
  `commit` is what the image was built from, and metadata is read at that
  commit.
- On `ghcr.io` the image must be under the owner of `repo`, because there the
  two owners are the same account. Other registries have no such tie, so their
  listings are not checked for it (see §7).
- Metadata comes from `package.json` (`temps` key), or when there is none from
  `Cargo.toml` (`[package]` and `[package.metadata.temps]`).
- Validation of an image listing: the digest exists in the registry it names
  and anyone can pull it, asked the way any client asks (the registry's
  standard anonymous token, then the manifest by digest). The request goes
  over HTTPS to a public host name (no address, no port), sends no
  credentials, has a timeout and follows no redirect. Nothing is built or
  run; the entry records `validation.build: "not_run"`. Listings by repository are compiled as before.
- The generated catalogue and the publish gate move to version 2. Released
  consoles accept version 2 and ignore the field they do not know.
- `registry/README.md` documents the new form.

Also built:

- Any public registry is accepted: the image pattern, the existence check
  (including Docker Hub, whose registry answers on another host than its
  name), the owner rule and the publish gate. Tests cover a second registry
  and Docker Hub with stand-ins, and the check was run by hand against real
  public images on Docker Hub, `ghcr.io` and a third registry.
- The top-level `README.md` is rewritten and `release.yml`, which built
  downloadable executables that nothing runs, is removed.

Waits for the first published image: switching the template's listing to it.
The plugins whose source lives in that repository are still the executables
of earlier Temps versions; publishing them as images is not in this plan.

### Phase 3: The CLI and guides point at the image flow (**built**)

Repository: this one.

- `temps plugin init` scaffolds either SDK: TypeScript by default, Rust with
  `--rust`. Both write a `Dockerfile`, `.dockerignore`, the image workflow and
  the check that the tag matches the version; neither writes `platforms`. The
  closing message names the next two commands (`temps plugin dev`, then
  `temps plugin add --build` to try it on an instance).
  - The TypeScript scaffold writes what the template has.
  - The Rust scaffold is a crate on `temps-plugin-sdk` with a manifest, one
    route and a page, a multi-stage `Dockerfile` that ends in a small image
    running as a non-root user with `/data` for its files, and
    `[package.metadata.temps]` in `Cargo.toml` so it can be listed. It depends
    on the SDK crate published on crates.io, not on a Git tag or a submodule.
  - Both name the SDK version the CLI was built with; the SDKs and the CLI are
    released from one commit, so that is the version just published. Neither
    ever names an SDK older than `0.1.0-beta.66`, the first that can run as a
    service.
  - Each scaffold is kept in step with its SDK. The Rust source is an example
    of the SDK crate, so the workspace compiles and tests it on every change.
    The TypeScript one is typechecked and started as a service, in a test,
    against the SDK source in this repository.
- `temps plugin build` no longer needs `platforms`: without it, it compiles
  for the machine it runs on, which is what `temps plugin dev <binary>` takes.
- `temps plugin publish` is removed, with the code that only it used (the
  native npm packaging, the ownership check and the submission for review).
  Pushing a version tag is how a plugin is published. Running the old command
  says so and names the tag workflow, instead of failing as an unknown
  command. `temps plugin build` stays for the local simulator.
- `skills/temps-plugin/references/publishing.md` becomes the three steps, for
  both SDKs, with the catalogue listing as the optional fourth. The SDK
  reference page links to it. CLI docs are regenerated.
- No server or console change is needed for the core flow.

### Phase 4: Agent Board is listed

Repository: `gotempsh/temps-agent-board`, then `gotempsh/plugins`.

**Built**, in a pull request to the board's repository:

- The service work (`Dockerfile`) and the catalogue metadata in `Cargo.toml`
  (name `agent-board`, title, summary, no host permissions).
- The image workflow, the same as the Rust scaffold's (pinned actions; the
  checkout fetches the Temps submodule the `Dockerfile` builds against).
- The Temps submodule points at the commit on `main` that merged plugins as
  services. It named a commit that exists only on that pull request's branch.
  The board's code needed no change: the SDK is the same at both commits. It
  keeps the submodule because its page is built from the console's
  components, which are not published as a package.

**Waits**: merging that pull request, tagging `v0.1.0`, making the package
public, then adding `registry/agent-board.json` with the printed `image` and
`commit`. It does not wait for the SDK release: it builds the SDK from the
submodule.

## 4. Order

1. Phase 3 merges here; Phase 2 merges in the catalogue. They are independent.
2. Phase 0: the libraries release, which publishes the SDKs. It carries the
   CLI of Phase 3 only if that merged first.
3. Phase 1: the template refreshes its lockfile against the published SDK,
   merges, and tags its first image.
4. Phase 4 can start as soon as Phase 2 is merged; it does not need the
   release.
5. The template's and Agent Board's listings go to the catalogue last.

## 5. Decisions

All four are settled.

- **What `temps plugin publish` becomes.** Decided: it is removed. The tag
  workflow is the only publishing path: it is reproducible, needs no local
  registry login, and prints what to share.
- **How a listing follows releases.** Decided: pinned by pull request. A new
  version is a pull request to the catalogue's repository (`gotempsh/plugins`)
  that changes `image` and `commit` in the plugin's listing file together, so
  each listed image is reviewed and never moves on its own. The plugin's own
  repository needs no pull request for it: its tag workflow prints the two
  values to paste.
- **Which registries a listing may name.** Decided: any public registry, with
  the image pinned by its `sha256` digest. The scaffolds and the template keep
  publishing to `ghcr.io`, which needs no account beyond the repository's.
  Adding by image directly keeps accepting any registry the server can pull
  from.
- **Which languages `temps plugin init` scaffolds.** Decided: TypeScript and
  Rust. A Rust author gets the same start as a TypeScript one (a plugin that
  runs, its `Dockerfile` and its image workflow) instead of copying Agent
  Board's repository and removing what is specific to it.

## 6. Not in this plan

- Signing. The catalogue stays unsigned discovery; an administrator reviews
  and approves a plugin's access when adding it. The separate signed registry
  still lists executables and is left alone.
- Telling an administrator that a listed plugin has a newer image than the one
  they approved.
- Building listed images in the catalogue's own CI, or checking that an image
  was built from the commit its listing names.
- Private registries for catalogue listings.

## 7. Risks

- **A listed image is whatever its author pushed.** The catalogue checks that
  it exists, not what it does. Mitigations already in Temps: the listing pins a
  digest, a plugin starts with no permissions, and every build waits for an
  administrator's approval.
- **Outside `ghcr.io`, nothing ties an image to the listed repository.** A
  listing could name source in one account and an image published by another.
  The pull request that adds or changes a listing is where that is reviewed;
  the digest pin means what was reviewed is what stays listed.
- **The catalogue's check asks hosts named in a pull request.** It runs in the
  catalogue's CI with no secrets, over HTTPS only, with a timeout, and sends
  nothing but the anonymous pull request for one manifest.
- **Older consoles.** A release from before plugins ran as services shows an
  image listing as a repository listing it cannot install. The catalogue's
  guide should say which Temps version image listings need.
- **An image that is not public cannot be listed.** A new `ghcr.io` package
  starts private; a listing whose image is private fails validation with a
  clear reason, and the workflow summary and guides say so.
- **Removing `plugin publish` is a breaking CLI change.** Its commit is marked
  breaking (`feat(cli)!`), which is what puts it in the changelog; the old
  command stays as a notice that says what replaced it.
- **Two scaffolds can drift from their SDKs.** A scaffold that no longer
  compiles is the first thing a new author meets. The tests in Phase 3 build
  both against the SDKs in this repository, so an SDK change that breaks one
  fails here. Both scaffolds name the SDK version the CLI was built with.
- **The arm64 half of a Rust image is compiled under emulation.** The Rust
  scaffold's workflow allows two hours for it and says how to publish for
  amd64 only. How long it takes on a hosted runner has not been measured.

## Acceptance criteria

1. In `gotempsh/plugins`, `bun test scripts` passes, and
   `bun scripts/catalog.ts --check` validates every listing against GitHub and
   the registry each image names, including at least one image listing. The
   tests cover an image on `ghcr.io`, on Docker Hub and on another registry,
   and refuse a tag without a digest on each.
2. The published `registry/catalog.json` has `schema_version` 2, and the
   entries for the template and Agent Board carry an `image` pinned by digest.
3. On a Temps instance built from `main`, Settings > Plugins shows **Add** on
   both entries, and Add deploys the listed image and adds the plugin.
4. `temps plugin add --image <the printed reference>` adds the template's
   plugin on an instance that has never seen it.
5. A project created by `temps plugin init`, and one created by
   `temps plugin init --rust`, each contains a `Dockerfile` and the image
   workflow, has no `platforms`, builds with `docker build`, and is added by
   `temps plugin add --build`. `init.test.ts` covers the files written for
   both, and a test builds each scaffold against its SDK in this repository.
6. `temps plugin publish` no longer exists as a publishing command: running it
   publishes nothing and prints how a plugin is published now, and a test
   covers that. No guide in this repository, the template or the catalogue
   tells an author to publish an executable.
7. The publishing guide describes the three steps for both SDKs and the
   optional catalogue listing.

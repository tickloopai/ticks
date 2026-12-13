import assert from "node:assert/strict";
import test from "node:test";
import { lockedCommit, mainPin, pinManifest, tickloopRepository } from "./bump-tickloop.mjs";

const head = "976a7d1156d19aa43bd12dd74a6632fca76f4c0c";
const older = "617b31e7732929dd94dfe38c9eeaf534d6ed18ed";
const tagObject = "0ac3368e0dc10495ae34e2ddb52258652bb41488";
const manifest = `[workspace.dependencies]
tickloop-tick-sdk = { git = "${tickloopRepository}", branch = "main" }
tickloop-ui = { git = "${tickloopRepository}", branch = "main", features = ["x"] }
other = { git = "https://github.com/example/other", branch = "main" }

[patch.crates-io]
crossterm = { git = "${tickloopRepository}", branch = "main" }
`;

test("pinManifest pins every Tickloop dependency and nothing else", () => {
  const pinned = pinManifest(manifest, "tag", "v0.3.0");
  assert.equal(pinned.match(/tag = "v0\.3\.0"/g).length, 3);
  assert.match(pinned, /other = \{ git = "https:\/\/github\.com\/example\/other", branch = "main" \}/);
  assert.equal(pinManifest(pinned, "rev", head).match(new RegExp(`rev = "${head}"`, "g")).length, 3);
});

test("pinManifest refuses a manifest without Tickloop dependencies", () => {
  assert.throws(() => pinManifest('other = { git = "https://github.com/example/other", branch = "main" }\n', "tag", "v0.3.0"), /no Tickloop dependency/);
});

test("mainPin takes the highest release tag naming the head of main", () => {
  const listed = [
    `${head}\trefs/heads/main`,
    `${tagObject}\trefs/tags/v0.3.0`,
    `${head}\trefs/tags/v0.3.0^{}`,
    `${head}\trefs/tags/v0.2.40`,
    `${older}\trefs/tags/v0.2.34`,
  ].join("\n");
  assert.deepEqual(mainPin(listed), { kind: "tag", name: "v0.3.0" });
});

test("mainPin compares an annotated tag by the commit it names", () => {
  assert.deepEqual(mainPin(`${head}\trefs/heads/main\n${head}\trefs/tags/v0.3.0\n`), { kind: "tag", name: "v0.3.0" });
  assert.deepEqual(mainPin(`${head}\trefs/heads/main\n${tagObject}\trefs/tags/v0.3.0\n${older}\trefs/tags/v0.3.0^{}\n`), { kind: "rev", name: head });
});

test("mainPin refuses a listing without main", () => {
  assert.throws(() => mainPin(`${head}\trefs/tags/v0.3.0\n`), /lists no refs\/heads\/main/);
});

test("lockedCommit requires every Tickloop package to resolve to the pin", () => {
  const source = commit => `source = "git+${tickloopRepository}?tag=v0.3.0#${commit}"`;
  assert.equal(lockedCommit(`${source(head)}\n${source(head)}\nsource = "registry+https://github.com/rust-lang/crates.io-index"\n`, "tag", "v0.3.0"), head);
  assert.throws(() => lockedCommit(`${source(head)}\nsource = "git+${tickloopRepository}?branch=main#${older}"\n`, "tag", "v0.3.0"), /does not resolve every Tickloop package/);
  assert.throws(() => lockedCommit(source(head), "tag", "v0.3.1"), /does not resolve/);
  assert.equal(lockedCommit(`source = "git+${tickloopRepository}?rev=${head}#${head}"\n`, "rev", head), head);
});

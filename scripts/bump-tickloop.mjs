// Pins the Tickloop crates in Cargo.toml and Cargo.lock and commits both: a published release, a full commit, or the
// head of Tickloop's main.
import { spawnSync } from "node:child_process";
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

export const tickloopRepository = "https://github.com/tickloopai/tickloop";
const root = fileURLToPath(new URL("..", import.meta.url));
const pinnedFiles = ["Cargo.toml", "Cargo.lock"];
const latestMain = "main";
const releaseVersion = /^(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)$/;
const fullCommit = /^[0-9a-f]{40}$/;
const mainHeadRef = "refs/heads/main";
// ls-remote lists an annotated tag twice: the tag object, then the commit it names under `^{}`.
const releaseTagRef = /^refs\/tags\/(v(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*))(\^\{\})?$/;
const tickloopPin = new RegExp(`(\\{ git = "${tickloopRepository.replaceAll(".", "\\.")}", )(?:branch|tag|rev) = "[^"]+"(?= \\}|, )`, "g");
// Every Tickloop crate comes from the one git source, so updating one updates them all.
const updatedPackage = "tickloop-tick-sdk";
const usage = `Usage: node scripts/bump-tickloop.mjs <X.Y.Z | full commit | ${latestMain}> [--resolve]`;

export function pinManifest(text, kind, name) {
  let count = 0;
  const pinned = text.replace(tickloopPin, (_, prefix) => { count++; return `${prefix}${kind} = "${name}"`; });
  if (count === 0) throw new Error("Cargo.toml has no Tickloop dependency to pin.");
  return pinned;
}

// The pin for the head of Tickloop's main: the highest release tag naming that commit, else the commit itself.
export function mainPin(lsRemoteOutput) {
  let head;
  const tagCommits = new Map();
  for (const line of lsRemoteOutput.trim().split("\n")) {
    const [commit, ref] = line.split("\t");
    if (ref === mainHeadRef) { head = commit; continue; }
    const match = releaseTagRef.exec(ref);
    if (match && (match[2] || !tagCommits.has(match[1]))) tagCommits.set(match[1], commit);
  }
  if (!head) throw new Error(`${tickloopRepository} lists no ${mainHeadRef}.`);
  const releases = [...tagCommits].filter(([, commit]) => commit === head).map(([tag]) => tag);
  if (releases.length === 0) return { kind: "rev", name: head };
  const parts = tag => tag.slice(1).split(".").map(Number);
  releases.sort((left, right) => parts(right).reduce((order, part, index) => order || part - parts(left)[index], 0));
  return { kind: "tag", name: releases[0] };
}

// The one commit Cargo.lock resolves the pin to; refuses a lockfile with any Tickloop package from another source.
export function lockedCommit(lockText, kind, name) {
  const prefix = `git+${tickloopRepository}?`;
  const sources = new Set([...lockText.matchAll(/^source = "([^"]+)"$/gm)].map(match => match[1]).filter(source => source.startsWith(prefix)));
  if (sources.size === 0) throw new Error("Cargo.lock has no Tickloop packages.");
  const escape = text => text.replaceAll(/[.?+]/g, "\\$&");
  const expected = new RegExp(`^${escape(prefix)}${kind}=${escape(name)}#([0-9a-f]{40})$`);
  const commits = new Set([...sources].map(source => expected.exec(source)?.[1]));
  if (commits.size !== 1 || commits.has(undefined)) throw new Error(`Cargo.lock does not resolve every Tickloop package to ${kind} ${name}:\n${[...sources].join("\n")}`);
  const [commit] = commits;
  if (kind === "rev" && commit !== name) throw new Error(`Cargo.lock resolves rev ${name} to ${commit}.`);
  return commit;
}

function run(program, args, options = {}) {
  const result = spawnSync(program, args, { cwd: root, encoding: "utf8", ...options });
  if (result.error) throw new Error(`Could not start ${program}: ${result.error.message}`);
  return result;
}

function listTickloopRefs(refs) {
  const listed = run("git", ["ls-remote", tickloopRepository, ...refs]);
  if (listed.status !== 0) throw new Error(`Cannot list the refs of ${tickloopRepository}: ${listed.stderr.trim()}`);
  return listed.stdout;
}

function pinnedFilesChanged() {
  const status = run("git", ["status", "--porcelain", "--", ...pinnedFiles]);
  if (status.status !== 0) throw new Error(`Could not inspect ${pinnedFiles.join(", ")}: ${status.stderr.trim()}`);
  return status.stdout.trim() !== "";
}

function resolvePin(version) {
  if (version === latestMain) return mainPin(listTickloopRefs([mainHeadRef, "refs/tags/v*"]));
  if (fullCommit.test(version)) return { kind: "rev", name: version };
  const tag = `v${version}`;
  if (!listTickloopRefs([`refs/tags/${tag}`]).trim()) throw new Error(`${tickloopRepository} has no tag ${tag}; release it there first.`);
  return { kind: "tag", name: tag };
}

function main() {
  const args = process.argv.slice(2);
  const isResolve = args.includes("--resolve");
  const versions = args.filter(arg => arg !== "--resolve");
  if (versions.length !== 1) throw new Error(usage);
  const [version] = versions;
  if (!(version === latestMain || releaseVersion.test(version) || fullCommit.test(version))) throw new Error(`VERSION must look like 0.3.0, be a full 40-character commit or be ${latestMain}, not '${version}'.`);
  if (isResolve && version !== latestMain) throw new Error(`--resolve resolves only ${latestMain}.`);
  if (pinnedFilesChanged()) throw new Error(`Commit or discard the changes to ${pinnedFiles.join(", ")} first; the bump commits them.`);
  const { kind, name } = resolvePin(version);
  if (isResolve) { process.stdout.write(`${kind === "tag" ? name.slice(1) : name}\n`); return; }
  const manifestPath = join(root, "Cargo.toml");
  const manifest = readFileSync(manifestPath, "utf8");
  const pinned = pinManifest(manifest, kind, name);
  if (pinned === manifest) {
    process.stdout.write(`Tickloop is already pinned to ${name} (${lockedCommit(readFileSync(join(root, "Cargo.lock"), "utf8"), kind, name)}); nothing to commit.\n`);
    return;
  }
  // The pinned files were clean when the bump began, so a step that fails puts them back as they were.
  try {
    writeFileSync(manifestPath, pinned);
    const updated = run("cargo", ["update", "--package", updatedPackage], { stdio: "inherit", env: { ...process.env, CARGO_NET_GIT_FETCH_WITH_CLI: "true" } });
    if (updated.status !== 0) throw new Error("cargo update failed.");
    const commit = lockedCommit(readFileSync(join(root, "Cargo.lock"), "utf8"), kind, name);
    const subject = kind === "tag" ? name : name.slice(0, 12);
    const committed = run("git", ["commit", "--quiet", "--message", `chore(deps): pin Tickloop crates to ${subject}`, "--", ...pinnedFiles]);
    if (committed.status !== 0) throw new Error(`git commit failed: ${committed.stderr.trim()}`);
    process.stdout.write(`Pinned Tickloop ${name} (${commit}) and committed ${pinnedFiles.join(", ")}.\n`);
  } catch (error) {
    run("git", ["checkout", "--quiet", "--", ...pinnedFiles]);
    throw error;
  }
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  try { main(); }
  catch (error) {
    process.stderr.write(`${error.message}\n`);
    process.exitCode = 1;
  }
}

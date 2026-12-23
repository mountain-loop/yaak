#!/usr/bin/env node

/**
 * AppImage update support for Yaak's Linux releases: the X-AppImage-* desktop keys that
 * AppImage managers such as AppManager read, the update information AppImageUpdate reads from
 * the AppImage's `.upd_info` section, and the `.zsync` file published beside each AppImage.
 *
 *   desktop-entry               Tauri's beforeBundleCommand on Linux: writes the AppImage's
 *                               desktop entry for the version and architecture being built.
 *   release-env --tag v…        The release job, before the build: the update information
 *                               linuxdeploy embeds (LDAI_UPDATE_INFORMATION), into $GITHUB_ENV.
 *   zsync --tag v…              The release job, after the build: checks the final AppImage
 *                               against the tag and its .deb, makes its .zsync beside it, and
 *                               rebuilds the AppImage from that .zsync offline.
 *   check-release --tag v… --assets <release assets json>
 *                               The release job, after uploading: the release's AppImage and
 *                               .zsync are the bytes this job built.
 *
 * Betas carry no update information. AppImageUpdate takes whatever the update information
 * names and compares only checksums, never versions, so a beta pointing at `latest` (GitHub's
 * newest stable release) would be "updated" to an older stable build, and `latest-pre` or
 * `latest-all` follow GitHub's creation order, which a stable patch made after a beta breaks.
 * Betas keep the desktop keys, so AppManager checks them by version through
 * X-AppImage-UpdateURL. Stable builds name `latest`, which never resolves to a prerelease.
 *
 * The built-in updater is untouched: the update information is embedded when linuxdeploy
 * makes the AppImage, before Tauri signs it, and the .zsync never enters latest.json.
 */

import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  appendFileSync,
  closeSync,
  createReadStream,
  existsSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  openSync,
  readdirSync,
  readFileSync,
  readlinkSync,
  readSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { machine, tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { parseArgs } from "node:util";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
export const CLIENT_DIR = path.join(ROOT, "crates-tauri/yaak-app-client");

export const OWNER = "mountain-loop";
export const REPOSITORY = "yaak";
/** Linux bundles are named after the Linux productName (tauri.linux.conf.json) */
export const FILE_PREFIX = "yaak";
export const DISPLAY_NAME = "Yaak";
export const HOMEPAGE = "https://yaak.app";
export const UPDATE_URL = `https://github.com/${OWNER}/${REPOSITORY}`;
/** Where desktop-entry writes, and where tauri.linux.conf.json's appimage.files reads */
export const DESKTOP_ENTRY_OUTPUT = path.join(CLIENT_DIR, "gen/appimage/yaak.desktop");

/**
 * Architectures Yaak ships AppImages for: the bundler's filename suffix, the AppImage
 * convention for X-AppImage-Arch, and the ELF e_machine of the AppImage's runtime.
 */
export const ARCHES = {
  x86_64: { appImage: "amd64", desktop: "x86_64", elfMachine: 62 },
  aarch64: { appImage: "aarch64", desktop: "aarch64", elfMachine: 183 },
};

const ARCH_ALIASES = {
  x86_64: "x86_64",
  amd64: "x86_64",
  x64: "x86_64",
  aarch64: "aarch64",
  arm64: "aarch64",
};

/** The ARCHES entry for a Rust, Debian, Node or uname architecture name */
export function resolveArch(name) {
  const key = ARCH_ALIASES[String(name ?? "").trim()];
  if (key == null) throw new Error(`Unsupported AppImage architecture "${name}"`);
  return { name: key, ...ARCHES[key] };
}

export function archForElfMachine(elfMachine) {
  const entry = Object.entries(ARCHES).find(([, arch]) => arch.elfMachine === elfMachine);
  if (entry == null) throw new Error(`Unsupported AppImage ELF machine ${elfMachine}`);
  return resolveArch(entry[0]);
}

const VERSION = /^\d+\.\d+\.\d+(?:-[0-9A-Za-z][0-9A-Za-z.-]*)?$/;

export function parseVersion(version) {
  const value = String(version ?? "").trim();
  if (!VERSION.test(value)) throw new Error(`"${version}" is not a release version`);
  return value;
}

/** The version a release tag (v2026.10.0, v2026.10.0-beta.1) ships */
export function versionFromTag(tag) {
  const value = String(tag ?? "").trim();
  if (!value.startsWith("v")) throw new Error(`Release tag "${tag}" does not start with "v"`);
  return parseVersion(value.slice(1));
}

export function isPrerelease(version) {
  return parseVersion(version).includes("-");
}

export function appImageName(version, arch) {
  return `${FILE_PREFIX}_${parseVersion(version)}_${resolveArch(arch).appImage}.AppImage`;
}

export function zsyncName(version, arch) {
  return `${appImageName(version, arch)}.zsync`;
}

export function releaseDownloadUrl(tag, name) {
  return `https://github.com/${OWNER}/${REPOSITORY}/releases/download/${tag}/${name}`;
}

/** The update information to embed, or null for a beta (see the note at the top) */
export function updateInformation(version, arch) {
  if (isPrerelease(version)) return null;
  const pattern = `${FILE_PREFIX}_*_${resolveArch(arch).appImage}.AppImage.zsync`;
  return `gh-releases-zsync|${OWNER}|${REPOSITORY}|latest|${pattern}`;
}

export function appImageDesktopKeys(version, arch) {
  return [
    ["X-AppImage-Name", DISPLAY_NAME],
    ["X-AppImage-Version", parseVersion(version)],
    ["X-AppImage-Arch", resolveArch(arch).desktop],
    ["X-AppImage-Homepage", HOMEPAGE],
    ["X-AppImage-UpdateURL", UPDATE_URL],
  ];
}

/** The `{{name}}` substitutions Tauri's bundler makes in a desktop template */
export function renderDesktopTemplate(template, values) {
  // A Windows checkout may have CRLF line endings; Linux, where Tauri reads it, has LF
  return template.replace(/\r\n/g, "\n").replace(/\{\{\s*([^}]*?)\s*\}\}/g, (match, name) => {
    const value = values[name];
    if (typeof value !== "string") throw new Error(`Desktop template uses unsupported ${match}`);
    return value;
  });
}

// Tauri's freedesktop categories for the bundle categories Yaak uses
const FREEDESKTOP_CATEGORIES = { DeveloperTool: "Development;" };

/**
 * The values Tauri renders the Linux desktop template with in a release build. The release
 * job compares the result with the .deb's entry, so a config change can't drift unnoticed.
 */
export function desktopTemplateValues(clientDir = CLIENT_DIR) {
  const readJson = (name) => JSON.parse(readFileSync(path.join(clientDir, name), "utf8"));
  const linux = readJson("tauri.linux.conf.json");
  const release = readJson("tauri.release.conf.json");
  const cargo = readFileSync(path.join(clientDir, "Cargo.toml"), "utf8");
  const binary = /^\[package\][^[]*?^name\s*=\s*"([^"]+)"/m.exec(cargo)?.[1];
  const categories = FREEDESKTOP_CATEGORIES[release.bundle?.category];
  if (binary == null) throw new Error("No package name in Cargo.toml");
  if (categories == null)
    throw new Error(`No freedesktop category for "${release.bundle?.category}"`);
  return {
    categories,
    comment: release.bundle?.shortDescription ?? "",
    exec: binary,
    icon: binary,
    name: linux.productName,
  };
}

export function appImageDesktopEntry(template, values, version, arch) {
  const base = renderDesktopTemplate(template, values).trimEnd();
  if (/^X-AppImage-/m.test(base))
    throw new Error("The desktop template already has X-AppImage keys");
  const keys = appImageDesktopKeys(version, arch).map(([key, value]) => `${key}=${value}`);
  return `${base}\n${keys.join("\n")}\n`;
}

/** The [Desktop Entry] group's keys, in order */
export function parseDesktopEntry(text) {
  const entries = [];
  let group = null;
  for (const raw of text.split(/\r?\n/)) {
    const line = raw.trim();
    if (line === "" || line.startsWith("#")) continue;
    if (line.startsWith("[")) {
      group = line;
      continue;
    }
    if (group !== "[Desktop Entry]") continue;
    const eq = line.indexOf("=");
    if (eq <= 0) throw new Error(`Malformed desktop entry line "${line}"`);
    entries.push([line.slice(0, eq).trim(), line.slice(eq + 1).trim()]);
  }
  return entries;
}

/**
 * Problems with the AppImage's desktop entry: each X-AppImage key once with its value, and
 * otherwise the .deb's entry exactly, when one is given.
 */
export function checkDesktopEntry(text, { version, arch, debText }) {
  const errors = [];
  const entries = parseDesktopEntry(text);
  for (const [key, value] of appImageDesktopKeys(version, arch)) {
    const found = entries.filter(([k]) => k === key);
    if (found.length !== 1 || found[0][1] !== value) {
      errors.push(
        `${key} is ${found.map(([, v]) => JSON.stringify(v)).join(", ") || "missing"}, expected "${value}"`,
      );
    }
  }
  if (debText != null) {
    const format = (list) => list.map(([k, v]) => `${k}=${v}`).join("\n");
    const own = format(entries.filter(([key]) => !key.startsWith("X-AppImage-")));
    const deb = format(parseDesktopEntry(debText));
    if (own !== deb)
      errors.push(`Desktop entry differs from the .deb's:\n--- AppImage\n${own}\n--- deb\n${deb}`);
  }
  return errors;
}

/**
 * Reads a 64-bit little-endian ELF (the AppImage's runtime): its machine, and its sections by
 * name. `read(offset, length)` returns those bytes, so a whole AppImage is never loaded.
 */
export function readElf(read) {
  const header = read(0, 64);
  if (header.length < 64 || header.readUInt32BE(0) !== 0x7f454c46)
    throw new Error("Not an ELF file");
  if (header[4] !== 2 || header[5] !== 1) throw new Error("Not a 64-bit little-endian ELF file");
  const machine = header.readUInt16LE(18);
  const sectionOffset = Number(header.readBigUInt64LE(40));
  const sectionSize = header.readUInt16LE(58);
  const sectionCount = header.readUInt16LE(60);
  const namesIndex = header.readUInt16LE(62);
  if (sectionOffset === 0 || sectionCount === 0 || sectionSize < 64 || namesIndex >= sectionCount) {
    throw new Error("ELF file has no section headers");
  }
  const table = read(sectionOffset, sectionSize * sectionCount);
  if (table.length < sectionSize * sectionCount)
    throw new Error("ELF section headers are truncated");
  const headers = Array.from({ length: sectionCount }, (_, i) => {
    const at = i * sectionSize;
    return {
      nameOffset: table.readUInt32LE(at),
      offset: Number(table.readBigUInt64LE(at + 24)),
      size: Number(table.readBigUInt64LE(at + 32)),
    };
  });
  const names = read(headers[namesIndex].offset, headers[namesIndex].size);
  const sections = new Map();
  for (const section of headers) {
    const end = names.indexOf(0, section.nameOffset);
    const name = names.toString("latin1", section.nameOffset, end < 0 ? names.length : end);
    if (name !== "") sections.set(name, { offset: section.offset, size: section.size });
  }
  return { machine, sections, read };
}

/** The update information in `.upd_info`, "" when the section is empty */
export function readUpdateInformation(elf) {
  const section = elf.sections.get(".upd_info");
  if (section == null) throw new Error("The AppImage runtime has no .upd_info section");
  const bytes = elf.read(section.offset, section.size);
  const end = bytes.indexOf(0);
  return bytes.toString("utf8", 0, end < 0 ? bytes.length : end).trim();
}

export function bufferReader(buffer) {
  return (offset, length) => buffer.subarray(offset, offset + length);
}

export function withFileReader(file, fn) {
  const fd = openSync(file, "r");
  try {
    return fn((offset, length) => {
      const buffer = Buffer.alloc(length);
      const bytes = readSync(fd, buffer, 0, length, offset);
      return buffer.subarray(0, bytes);
    });
  } finally {
    closeSync(fd);
  }
}

/**
 * Problems with the AppImage's runtime: built for the architecture its name says, carrying
 * exactly the update information this release should embed.
 */
export function checkAppImageRuntime(elf, { version, arch }) {
  const errors = [];
  const expected = resolveArch(arch);
  if (elf.machine !== expected.elfMachine) {
    errors.push(
      `AppImage runtime is ELF machine ${elf.machine}, expected ${expected.elfMachine} (${expected.name})`,
    );
  }
  const embedded = readUpdateInformation(elf);
  const wanted = updateInformation(version, arch) ?? "";
  if (embedded !== wanted) {
    errors.push(
      `AppImage update information is ${JSON.stringify(embedded)}, expected ${JSON.stringify(wanted)}`,
    );
  }
  return errors;
}

/** The one AppImage in the bundler's appimage folder, which must be this release's */
export function findAppImage(names, version) {
  const appImages = names.filter((name) => name.endsWith(".AppImage"));
  if (appImages.length !== 1) {
    throw new Error(
      `Expected one .AppImage, found ${appImages.length}: ${appImages.join(", ") || "none"}`,
    );
  }
  const name = appImages[0];
  const prefix = `${FILE_PREFIX}_${parseVersion(version)}_`;
  if (!name.startsWith(prefix)) {
    throw new Error(`AppImage "${name}" is not named ${prefix}<arch>.AppImage`);
  }
  const suffix = name.slice(prefix.length, -".AppImage".length);
  const arch = Object.keys(ARCHES).find((key) => ARCHES[key].appImage === suffix);
  if (arch == null) throw new Error(`AppImage "${name}" names an unsupported architecture`);
  return { name, arch: resolveArch(arch) };
}

/** The header of a .zsync file: its fields up to the blank line before the checksums */
export function parseZsyncHeader(buffer) {
  const end = buffer.indexOf("\n\n");
  if (end < 0) throw new Error("The .zsync file has no header");
  const fields = new Map();
  for (const line of buffer.toString("latin1", 0, end).split("\n")) {
    const colon = line.indexOf(":");
    if (colon <= 0) throw new Error(`Malformed .zsync header line "${line}"`);
    const key = line.slice(0, colon);
    if (fields.has(key)) throw new Error(`The .zsync header repeats ${key}`);
    fields.set(key, line.slice(colon + 1).trim());
  }
  return fields;
}

/**
 * Problems with a .zsync header, against the AppImage it should rebuild. SHA-1 is required:
 * AppManager and AppImageUpdate read it, and zsync 0.8's SHA-256-only header has none.
 */
export function checkZsyncHeader(fields, { name, url, length, sha1 }) {
  const expected = {
    Filename: name,
    URL: url,
    Length: String(length),
    "SHA-1": sha1.toLowerCase(),
  };
  const errors = [];
  if (!fields.has("zsync")) errors.push("The .zsync header has no zsync version");
  for (const [key, value] of Object.entries(expected)) {
    const actual = key === "SHA-1" ? fields.get(key)?.toLowerCase() : fields.get(key);
    if (actual !== value)
      errors.push(`.zsync ${key} is ${JSON.stringify(actual ?? null)}, expected "${value}"`);
  }
  return errors;
}

/**
 * Problems with the release's assets (GitHub's REST asset list) against the files this job
 * built: each present once, the same size, and the same SHA-256 where GitHub reports one.
 */
export function checkReleaseAssets(assets, expected) {
  const errors = [];
  for (const file of expected) {
    const found = assets.filter((asset) => asset.name === file.name);
    if (found.length !== 1) {
      errors.push(`Release has ${found.length} assets named ${file.name}`);
      continue;
    }
    const asset = found[0];
    if (asset.size !== file.size)
      errors.push(`${file.name} is ${asset.size} bytes on the release, ${file.size} here`);
    if (asset.digest != null && asset.digest !== `sha256:${file.sha256}`) {
      errors.push(`${file.name} on the release is ${asset.digest}, sha256:${file.sha256} here`);
    }
  }
  return errors;
}

export async function fileHashes(file) {
  const sha1 = createHash("sha1");
  const sha256 = createHash("sha256");
  for await (const chunk of createReadStream(file)) {
    sha1.update(chunk);
    sha256.update(chunk);
  }
  return { sha1: sha1.digest("hex"), sha256: sha256.digest("hex"), size: statSync(file).size };
}

function configVersion() {
  return parseVersion(
    JSON.parse(readFileSync(path.join(CLIENT_DIR, "tauri.conf.json"), "utf8")).version,
  );
}

function fail(errors) {
  if (errors.length === 0) return;
  for (const error of errors) console.error(`error: ${error}`);
  process.exit(1);
}

function run(command, args, options = {}) {
  const result = spawnSync(command, args, { encoding: "utf8", ...options });
  if (result.error != null) throw new Error(`${command}: ${result.error.message}`);
  if (result.status !== 0) {
    throw new Error(
      `${command} ${args.join(" ")} exited ${result.status}\n${result.stdout}${result.stderr}`,
    );
  }
  return result.stdout;
}

/**
 * The AppImage's own desktop entry (the root one AppImage tools read), extracted by its runtime.
 * The root entry is a symlink to usr/share/applications/, and the runtime's pattern never
 * crosses a `/`, so each path is extracted by name into the same squashfs-root.
 */
export function extractDesktopEntry(appImage) {
  const dir = mkdtempSync(path.join(tmpdir(), "yaak-appimage-"));
  const rootEntry = `${FILE_PREFIX}.desktop`;
  const appsEntry = `usr/share/applications/${FILE_PREFIX}.desktop`;
  try {
    for (const entry of [rootEntry, appsEntry]) {
      run(path.resolve(appImage), ["--appimage-extract", entry], { cwd: dir });
    }
    const extracted = path.join(dir, "squashfs-root");
    const root = path.join(extracted, rootEntry);
    const apps = path.join(extracted, appsEntry);
    if (!existsSync(apps)) throw new Error(`The AppImage has no ${appsEntry}`);
    let rootStat;
    try {
      rootStat = lstatSync(root);
    } catch {
      throw new Error(`The AppImage has no root ${rootEntry}`);
    }
    if (rootStat.isSymbolicLink() && !existsSync(root)) {
      throw new Error(
        `The AppImage's root ${rootEntry} points to ${readlinkSync(root)}, which it lacks`,
      );
    }
    const text = readFileSync(root, "utf8");
    if (text !== readFileSync(apps, "utf8")) {
      throw new Error(`The AppImage's root ${rootEntry} differs from its ${appsEntry}`);
    }
    return text;
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

function debDesktopEntry(bundleDir, version) {
  const dir = path.join(bundleDir, "deb");
  const debs = existsSync(dir) ? readdirSync(dir).filter((name) => name.endsWith(".deb")) : [];
  if (debs.length !== 1 || !debs[0].startsWith(`${FILE_PREFIX}_${version}_`)) {
    throw new Error(
      `Expected this release's one .deb in ${dir}, found ${debs.join(", ") || "none"}`,
    );
  }
  const extracted = mkdtempSync(path.join(tmpdir(), "yaak-deb-"));
  try {
    run("dpkg-deb", ["-x", path.join(dir, debs[0]), extracted]);
    return readFileSync(
      path.join(extracted, `usr/share/applications/${FILE_PREFIX}.desktop`),
      "utf8",
    );
  } finally {
    rmSync(extracted, { recursive: true, force: true });
  }
}

const commands = {
  "desktop-entry"(values) {
    if ((process.env.TAURI_ENV_PLATFORM ?? "linux") !== "linux") return;
    const arch = resolveArch(values.arch ?? process.env.TAURI_ENV_ARCH);
    const version = configVersion();
    const template = readFileSync(path.join(CLIENT_DIR, "template.desktop"), "utf8");
    const entry = appImageDesktopEntry(template, desktopTemplateValues(), version, arch.name);
    mkdirSync(path.dirname(DESKTOP_ENTRY_OUTPUT), { recursive: true });
    writeFileSync(DESKTOP_ENTRY_OUTPUT, entry);
    console.log(
      `Wrote the AppImage desktop entry for ${version} ${arch.name} to ${DESKTOP_ENTRY_OUTPUT}`,
    );
  },

  "release-env"(values) {
    const version = versionFromTag(values.tag);
    if (configVersion() !== version)
      fail([`tauri.conf.json is ${configVersion()}, the tag is ${version}`]);
    const arch = resolveArch(values.arch ?? machine());
    const info = updateInformation(version, arch.name);
    const env = [
      `YAAK_APPIMAGE=${appImageName(version, arch.name)}`,
      `YAAK_APPIMAGE_ZSYNC=${zsyncName(version, arch.name)}`,
    ];
    // linuxdeploy's AppImage plugin passes it to appimagetool, which writes .upd_info
    if (info != null) env.push(`LDAI_UPDATE_INFORMATION=${info}`);
    console.log(
      info == null
        ? `${version} is a beta: no update information is embedded`
        : `Embedding ${info}`,
    );
    if (process.env.GITHUB_ENV) appendFileSync(process.env.GITHUB_ENV, `${env.join("\n")}\n`);
    else console.log(env.join("\n"));
  },

  async zsync(values) {
    const version = versionFromTag(values.tag);
    if (configVersion() !== version)
      fail([`tauri.conf.json is ${configVersion()}, the tag is ${version}`]);
    const bundleDir = path.resolve(values["bundle-dir"]);
    const appImageDir = path.join(bundleDir, "appimage");
    const { name, arch } = findAppImage(readdirSync(appImageDir), version);
    const appImage = path.join(appImageDir, name);
    const errors = [];
    if (process.env.YAAK_APPIMAGE != null && process.env.YAAK_APPIMAGE !== name) {
      errors.push(`Built ${name}, release-env expected ${process.env.YAAK_APPIMAGE}`);
    }
    errors.push(
      ...withFileReader(appImage, (read) =>
        checkAppImageRuntime(readElf(read), { version, arch: arch.name }),
      ),
    );
    const desktop = extractDesktopEntry(appImage);
    errors.push(
      ...checkDesktopEntry(desktop, {
        version,
        arch: arch.name,
        debText: debDesktopEntry(bundleDir, version),
      }),
    );
    fail(errors);

    const output = `${appImage}.zsync`;
    const url = releaseDownloadUrl(values.tag, name);
    rmSync(output, { force: true });
    run(values.zsyncmake ?? "zsyncmake", ["-u", url, "-o", output, appImage]);
    const hashes = await fileHashes(appImage);
    fail(
      checkZsyncHeader(parseZsyncHeader(readFileSync(output)), {
        name,
        url,
        length: hashes.size,
        sha1: hashes.sha1,
      }),
    );
    // Rebuild the AppImage from the .zsync with the AppImage itself as the seed: every block
    // comes from the seed, so nothing is downloaded, and zsync checks the whole-file SHA-1
    const dir = mkdtempSync(path.join(tmpdir(), "yaak-zsync-"));
    try {
      run(values.zsync ?? "zsync", ["-q", "-i", appImage, "-o", path.join(dir, name), output], {
        cwd: dir,
      });
      const rebuilt = await fileHashes(path.join(dir, name));
      if (rebuilt.sha256 !== hashes.sha256)
        fail([`The .zsync rebuilt a different file than ${name}`]);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
    console.log(`Wrote ${output} for ${url}`);
  },

  async "check-release"(values) {
    const version = versionFromTag(values.tag);
    const appImageDir = path.join(path.resolve(values["bundle-dir"]), "appimage");
    const { name } = findAppImage(readdirSync(appImageDir), version);
    const expected = [];
    for (const file of [name, `${name}.zsync`]) {
      expected.push({ name: file, ...(await fileHashes(path.join(appImageDir, file))) });
    }
    const assets = JSON.parse(readFileSync(values.assets, "utf8"));
    fail(checkReleaseAssets(assets, expected));
    console.log(
      `The release's ${expected.map((file) => file.name).join(" and ")} match this build`,
    );
  },
};

if (
  process.argv[1] != null &&
  import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href
) {
  const { values, positionals } = parseArgs({
    allowPositionals: true,
    options: {
      tag: { type: "string" },
      arch: { type: "string" },
      "bundle-dir": { type: "string", default: path.join(ROOT, "target/release/bundle") },
      assets: { type: "string" },
      zsyncmake: { type: "string" },
      zsync: { type: "string" },
    },
  });
  const command = commands[positionals[0]];
  if (command == null) {
    console.error(`Usage: appimage-update.mjs <${Object.keys(commands).join("|")}> [--tag v…]`);
    process.exit(2);
  }
  try {
    await command(values);
  } catch (error) {
    fail([error instanceof Error ? error.message : String(error)]);
  }
}

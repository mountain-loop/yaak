import { spawnSync } from "node:child_process";
import { chmodSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, test } from "vitest";
import {
  appImageDesktopEntry,
  appImageName,
  archForElfMachine,
  bufferReader,
  checkAppImageRuntime,
  checkDesktopEntry,
  checkReleaseAssets,
  checkZsyncHeader,
  CLIENT_DIR,
  DESKTOP_ENTRY_OUTPUT,
  desktopTemplateValues,
  extractDesktopEntry,
  FILE_PREFIX,
  findAppImage,
  isPrerelease,
  parseDesktopEntry,
  parseZsyncHeader,
  readElf,
  readUpdateInformation,
  releaseDownloadUrl,
  renderDesktopTemplate,
  resolveArch,
  updateInformation,
  versionFromTag,
  zsyncName,
} from "./appimage-update.mjs";

const SCRIPT = fileURLToPath(new URL("./appimage-update.mjs", import.meta.url));
const ROOT = path.resolve(path.dirname(SCRIPT), "..");

const BOTH = [
  { arch: "x86_64", appImage: "amd64", machine: 62 },
  { arch: "aarch64", appImage: "aarch64", machine: 183 },
];

// What Tauri renders into the 2026.9.1 rpm's yaak.desktop, as extracted from that release
const RELEASED_DEB_ENTRY = `[Desktop Entry]
Categories=Development;
Comment=Play with APIs, intuitively
Exec=yaak-app-client
Icon=yaak-app-client
Name=yaak
StartupWMClass=yaak-app-client
Terminal=false
Type=Application
`;

/** A minimal 64-bit little-endian ELF with a .upd_info section, like an AppImage runtime */
function makeElf({ machine = 62, updInfo = "", sections = [".upd_info"], elfClass = 2 } = {}) {
  const names = ["", ...sections, ".shstrtab"];
  const nameTable = Buffer.from(names.map((name) => `${name}\0`).join(""), "latin1");
  const updInfoBytes = Buffer.alloc(1024);
  updInfoBytes.write(updInfo, "utf8");
  const dataOffset = 64;
  const namesOffset = dataOffset + updInfoBytes.length;
  const tableOffset = namesOffset + nameTable.length;
  const header = Buffer.alloc(64);
  header.writeUInt32BE(0x7f454c46, 0);
  header[4] = elfClass;
  header[5] = 1;
  header.writeUInt16LE(machine, 18);
  header.writeBigUInt64LE(BigInt(tableOffset), 40);
  header.writeUInt16LE(64, 58);
  header.writeUInt16LE(names.length, 60);
  header.writeUInt16LE(names.length - 1, 62);
  const table = Buffer.alloc(64 * names.length);
  let nameOffset = 0;
  names.forEach((name, i) => {
    table.writeUInt32LE(nameOffset, i * 64);
    nameOffset += Buffer.byteLength(name) + 1;
    if (name === ".upd_info") {
      table.writeBigUInt64LE(BigInt(dataOffset), i * 64 + 24);
      table.writeBigUInt64LE(BigInt(updInfoBytes.length), i * 64 + 32);
    } else if (name === ".shstrtab") {
      table.writeBigUInt64LE(BigInt(namesOffset), i * 64 + 24);
      table.writeBigUInt64LE(BigInt(nameTable.length), i * 64 + 32);
    }
  });
  return readElf(bufferReader(Buffer.concat([header, updInfoBytes, nameTable, table])));
}

function zsyncHeader(fields) {
  const lines = Object.entries(fields).map(([key, value]) => `${key}: ${value}`);
  return Buffer.concat([
    Buffer.from(`${lines.join("\n")}\n\n`, "latin1"),
    Buffer.from([0, 1, 2, 3]),
  ]);
}

describe("versions and architectures", () => {
  test("release tags give their version, and betas are prereleases", () => {
    expect(versionFromTag("v2026.10.0")).toBe("2026.10.0");
    expect(versionFromTag("v2026.10.0-beta.4")).toBe("2026.10.0-beta.4");
    expect(isPrerelease("2026.10.0")).toBe(false);
    expect(isPrerelease("2026.10.0-beta.4")).toBe(true);
  });

  test.each([
    "2026.10.0",
    "v2026.10",
    "vv2026.10.0",
    "v2026.10.0-",
    "refs/tags/v2026.10.0",
    "",
    undefined,
  ])("rejects the tag %j", (tag) => expect(() => versionFromTag(tag)).toThrow());

  test("architecture names from Rust, uname, Node and Debian resolve to the two AppImage arches", () => {
    for (const name of ["x86_64", "amd64", "x64"]) expect(resolveArch(name).name).toBe("x86_64");
    for (const name of ["aarch64", "arm64"]) expect(resolveArch(name).name).toBe("aarch64");
    for (const name of ["armhf", "i686", "riscv64", "", undefined])
      expect(() => resolveArch(name)).toThrow();
    expect(archForElfMachine(62).name).toBe("x86_64");
    expect(archForElfMachine(183).name).toBe("aarch64");
    expect(() => archForElfMachine(40)).toThrow();
  });
});

describe.each(BOTH)("$arch release names and update information", ({ arch, appImage }) => {
  test("names match the bundler's AppImage and the website's expected .zsync", () => {
    expect(appImageName("2026.10.0", arch)).toBe(`yaak_2026.10.0_${appImage}.AppImage`);
    expect(zsyncName("2026.10.0", arch)).toBe(`yaak_2026.10.0_${appImage}.AppImage.zsync`);
    expect(releaseDownloadUrl("v2026.10.0", appImageName("2026.10.0", arch))).toBe(
      `https://github.com/mountain-loop/yaak/releases/download/v2026.10.0/yaak_2026.10.0_${appImage}.AppImage`,
    );
  });

  test("stable builds follow GitHub's latest stable release for their own architecture", () => {
    expect(updateInformation("2026.10.0", arch)).toBe(
      `gh-releases-zsync|mountain-loop|yaak|latest|yaak_*_${appImage}.AppImage.zsync`,
    );
  });

  test("betas embed no update information", () => {
    expect(updateInformation("2026.10.0-beta.1", arch)).toBeNull();
  });
});

describe("desktop entry", () => {
  const template = readFileSync(path.join(CLIENT_DIR, "template.desktop"), "utf8");

  test("Tauri's template values come from the release config", () => {
    expect(desktopTemplateValues()).toEqual({
      categories: "Development;",
      comment: "Play with APIs, intuitively",
      exec: "yaak-app-client",
      icon: "yaak-app-client",
      name: "yaak",
    });
    expect(renderDesktopTemplate(template, desktopTemplateValues())).toBe(RELEASED_DEB_ENTRY);
    // As a Windows checkout's release job reads it
    const crlf = template.replace(/\r?\n/g, "\r\n");
    expect(renderDesktopTemplate(crlf, desktopTemplateValues())).toBe(RELEASED_DEB_ENTRY);
  });

  test.each(BOTH)(
    "the $arch AppImage gets the .deb's entry plus the X-AppImage keys",
    ({ arch }) => {
      const entry = appImageDesktopEntry(template, desktopTemplateValues(), "2026.10.0", arch);
      expect(entry).toBe(
        `${RELEASED_DEB_ENTRY}X-AppImage-Name=Yaak
X-AppImage-Version=2026.10.0
X-AppImage-Arch=${arch}
X-AppImage-Homepage=https://yaak.app
X-AppImage-UpdateURL=https://github.com/mountain-loop/yaak
`,
      );
      expect(
        checkDesktopEntry(entry, { version: "2026.10.0", arch, debText: RELEASED_DEB_ENTRY }),
      ).toEqual([]);
    },
  );

  test("a beta's version is its full version", () => {
    const entry = appImageDesktopEntry(
      template,
      desktopTemplateValues(),
      "2026.10.0-beta.4",
      "x86_64",
    );
    expect(parseDesktopEntry(entry)).toContainEqual(["X-AppImage-Version", "2026.10.0-beta.4"]);
  });

  test("templates with placeholders Tauri's values don't cover are refused", () => {
    expect(() =>
      renderDesktopTemplate("Exec={{exec}}\nMimeType={{mime_type}}", { exec: "x" }),
    ).toThrow("{{mime_type}}");
    expect(() => renderDesktopTemplate("{{#if comment}}", {})).toThrow();
    expect(() => appImageDesktopEntry("X-AppImage-Version=1", {}, "2026.10.0", "x86_64")).toThrow();
  });

  test("problems with a built entry are reported", () => {
    const good = appImageDesktopEntry(template, desktopTemplateValues(), "2026.10.0", "x86_64");
    const check = (text, version = "2026.10.0", arch = "x86_64") =>
      checkDesktopEntry(text, { version, arch, debText: RELEASED_DEB_ENTRY });
    expect(check(good, "2026.10.1")).toEqual([expect.stringContaining("X-AppImage-Version")]);
    expect(check(good, "2026.10.0", "aarch64")).toEqual([
      expect.stringContaining("X-AppImage-Arch"),
    ]);
    expect(check(good.replace(/^X-AppImage-UpdateURL=.*\n/m, ""))).toEqual([
      expect.stringContaining("X-AppImage-UpdateURL is missing"),
    ]);
    expect(check(`${good}X-AppImage-Name=Other\n`)).toEqual([
      expect.stringContaining("X-AppImage-Name"),
    ]);
    expect(check(good.replace("Name=yaak", "Name=Yaak"))).toEqual([
      expect.stringContaining("differs from the .deb"),
    ]);
    expect(check(RELEASED_DEB_ENTRY)).toHaveLength(5);
  });

  test("Tauri's Linux config writes and reads the same desktop entry", () => {
    const linux = JSON.parse(readFileSync(path.join(CLIENT_DIR, "tauri.linux.conf.json"), "utf8"));
    const pkg = JSON.parse(readFileSync(path.join(ROOT, "package.json"), "utf8"));
    expect(linux.productName).toBe(FILE_PREFIX);
    expect(linux.build.beforeBundleCommand).toBe(
      "npm --prefix ../.. run client:tauri-before-bundle-linux",
    );
    expect(pkg.scripts["client:tauri-before-bundle-linux"]).toBe(
      "node scripts/appimage-update.mjs desktop-entry",
    );
    const source =
      linux.bundle.linux.appimage.files[`/usr/share/applications/${FILE_PREFIX}.desktop`];
    expect(path.resolve(CLIENT_DIR, source)).toBe(DESKTOP_ENTRY_OUTPUT);
  });
});

// A stand-in for an AppImage's runtime: `--appimage-extract <path>` writes only the entries that
// path names into ./squashfs-root, as the real runtime's pattern never crosses a `/`. `layout`
// picks what the AppImage holds at its root.
function fakeAppImage(dir, layout) {
  const file = path.join(dir, "fake.AppImage");
  writeFileSync(
    file,
    `#!/bin/sh
[ "$1" = --appimage-extract ] || exit 2
mkdir -p squashfs-root/usr/share/applications
case "$2" in
  yaak.desktop)
    case "${layout}" in
      symlink|dangling) ln -sf usr/share/applications/yaak.desktop squashfs-root/yaak.desktop ;;
      other) printf 'other\\n' > squashfs-root/yaak.desktop ;;
    esac ;;
  usr/share/applications/yaak.desktop)
    [ "${layout}" = dangling ] || cp "${path.join(dir, "entry.desktop")}" squashfs-root/usr/share/applications/yaak.desktop ;;
  '*.desktop')
    [ "${layout}" = symlink ] && ln -sf usr/share/applications/yaak.desktop squashfs-root/yaak.desktop ;;
esac
exit 0
`,
  );
  chmodSync(file, 0o755);
  return file;
}

describe.skipIf(process.platform === "win32")("extracting the AppImage's desktop entry", () => {
  const entry = `${RELEASED_DEB_ENTRY}X-AppImage-Version=2026.10.0\n`;
  function extract(layout) {
    const dir = mkdtempSync(path.join(tmpdir(), "yaak-fake-appimage-"));
    try {
      writeFileSync(path.join(dir, "entry.desktop"), entry);
      return extractDesktopEntry(fakeAppImage(dir, layout));
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  }

  test("reads the root entry through its symlink into usr/share/applications", () => {
    expect(extract("symlink")).toBe(entry);
  });

  test("an AppImage with no root entry, or one pointing nowhere, is refused", () => {
    expect(() => extract("none")).toThrow("has no root yaak.desktop");
    expect(() => extract("dangling")).toThrow("has no usr/share/applications/yaak.desktop");
  });

  test("a root entry that differs from usr/share/applications's is refused", () => {
    expect(() => extract("other")).toThrow("differs from its usr/share/applications/yaak.desktop");
  });
});

describe("AppImage runtime", () => {
  test.each(BOTH)(
    "a stable $arch runtime with its update information passes",
    ({ arch, machine }) => {
      const elf = makeElf({ machine, updInfo: updateInformation("2026.10.0", arch) });
      expect(readUpdateInformation(elf)).toBe(updateInformation("2026.10.0", arch));
      expect(checkAppImageRuntime(elf, { version: "2026.10.0", arch })).toEqual([]);
    },
  );

  test.each(BOTH)("a beta $arch runtime must carry no update information", ({ arch, machine }) => {
    expect(
      checkAppImageRuntime(makeElf({ machine }), { version: "2026.10.0-beta.1", arch }),
    ).toEqual([]);
    const pointed = makeElf({ machine, updInfo: updateInformation("2026.10.0", arch) });
    expect(checkAppImageRuntime(pointed, { version: "2026.10.0-beta.1", arch })).toEqual([
      expect.stringContaining("update information"),
    ]);
  });

  test("a runtime for the other architecture, or naming the other one's files, is refused", () => {
    const amd64Info = updateInformation("2026.10.0", "x86_64");
    expect(
      checkAppImageRuntime(makeElf({ machine: 62, updInfo: amd64Info }), {
        version: "2026.10.0",
        arch: "aarch64",
      }),
    ).toEqual([
      expect.stringContaining("ELF machine 62"),
      expect.stringContaining("update information"),
    ]);
    expect(
      checkAppImageRuntime(makeElf({ machine: 62 }), { version: "2026.10.0", arch: "x86_64" }),
    ).toEqual([expect.stringContaining('update information is ""')]);
  });

  test("files that are not 64-bit ELF runtimes with .upd_info are refused", () => {
    expect(() => readElf(bufferReader(Buffer.from("#!/bin/sh\n".padEnd(64))))).toThrow(
      "Not an ELF",
    );
    expect(() => makeElf({ elfClass: 1 })).toThrow("64-bit");
    expect(() => readUpdateInformation(makeElf({ sections: [".text"] }))).toThrow(".upd_info");
  });
});

describe("finding the built AppImage", () => {
  test.each(BOTH)("finds the one $arch AppImage beside the AppDir", ({ arch, appImage }) => {
    const name = `yaak_2026.10.0_${appImage}.AppImage`;
    expect(findAppImage(["yaak.AppDir", name, `${name}.sig`], "2026.10.0")).toEqual({
      name,
      arch: resolveArch(arch),
    });
  });

  test.each([
    [[], "found 0"],
    [["yaak_2026.10.0_amd64.AppImage", "yaak_2026.10.0_aarch64.AppImage"], "found 2"],
    [["yaak_2026.9.1_amd64.AppImage"], "is not named"],
    [["Yaak_2026.10.0_amd64.AppImage"], "is not named"],
    [["yaak-cef_2026.10.0_amd64.AppImage"], "is not named"],
    [["yaak_2026.10.0_x86_64.AppImage"], "unsupported architecture"],
  ])("refuses %j", (names, message) => {
    expect(() => findAppImage(names, "2026.10.0")).toThrow(message);
  });
});

describe(".zsync header", () => {
  const name = "yaak_2026.10.0_amd64.AppImage";
  const url = releaseDownloadUrl("v2026.10.0", name);
  const sha1 = "7ec2fc06ccd2ff6b9c945ec499b1396a7154ae71";
  const fields = {
    zsync: "0.6.2",
    Filename: name,
    MTime: "Sun, 20 Dec 2026 16:21:05 -0700",
    Blocksize: "4096",
    Length: "154397176",
    "Hash-Lengths": "2,2,5",
    URL: url,
    "SHA-1": sha1,
  };
  const expected = { name, url, length: 154397176, sha1 };

  test("zsyncmake 0.6.2's header for the final AppImage passes", () => {
    expect(checkZsyncHeader(parseZsyncHeader(zsyncHeader(fields)), expected)).toEqual([]);
  });

  test.each([
    ["Filename", { Filename: "yaak_2026.10.0_aarch64.AppImage" }],
    ["URL", { URL: name }],
    ["URL", { URL: releaseDownloadUrl("v2026.10.1", name) }],
    ["Length", { Length: "1" }],
    ["SHA-1", { "SHA-1": "0".repeat(40) }],
  ])("a wrong %s is reported", (key, change) => {
    const errors = checkZsyncHeader(
      parseZsyncHeader(zsyncHeader({ ...fields, ...change })),
      expected,
    );
    expect(errors).toEqual([expect.stringContaining(`.zsync ${key}`)]);
  });

  test("zsync 0.8's SHA-256-only header is refused, since AppImage tools need SHA-1", () => {
    const { "SHA-1": _, ...modern } = fields;
    const header = { ...modern, zsync: "0.8.0", "File-Hash": `SHA-256:${"a".repeat(64)}` };
    expect(checkZsyncHeader(parseZsyncHeader(zsyncHeader(header)), expected)).toEqual([
      expect.stringContaining(".zsync SHA-1 is null"),
    ]);
  });

  test("malformed headers are refused", () => {
    expect(() => parseZsyncHeader(Buffer.from("zsync: 0.6.2\nFilename: x"))).toThrow("no header");
    expect(() => parseZsyncHeader(Buffer.from("zsync: 0.6.2\nURL: a\nURL: b\n\n"))).toThrow(
      "repeats URL",
    );
    expect(() => parseZsyncHeader(Buffer.from("zsync 0.6.2\n\n"))).toThrow("Malformed");
  });
});

describe("uploaded release assets", () => {
  const files = [
    { name: "yaak_2026.10.0_amd64.AppImage", size: 100, sha256: "a".repeat(64) },
    { name: "yaak_2026.10.0_amd64.AppImage.zsync", size: 10, sha256: "b".repeat(64) },
  ];
  const asset = (file, change = {}) => ({
    name: file.name,
    size: file.size,
    digest: `sha256:${file.sha256}`,
    ...change,
  });
  const other = { name: "yaak_2026.10.0_aarch64.AppImage", size: 5, digest: null };

  test("the release's AppImage and .zsync match this job's files", () => {
    expect(checkReleaseAssets([other, ...files.map((file) => asset(file))], files)).toEqual([]);
  });

  test("GitHub's digest is used when it reports one, the size otherwise", () => {
    expect(
      checkReleaseAssets(
        files.map((file) => asset(file, { digest: null })),
        files,
      ),
    ).toEqual([]);
    expect(
      checkReleaseAssets(
        [asset(files[0]), asset(files[1], { digest: `sha256:${"c".repeat(64)}` })],
        files,
      ),
    ).toEqual([expect.stringContaining("on the release is sha256:ccc")]);
    expect(checkReleaseAssets([asset(files[0], { size: 99 }), asset(files[1])], files)).toEqual([
      expect.stringContaining("99 bytes on the release"),
    ]);
  });

  test("a missing or doubled asset is reported", () => {
    expect(checkReleaseAssets([asset(files[0])], files)).toEqual([
      expect.stringContaining("0 assets named yaak_2026.10.0_amd64.AppImage.zsync"),
    ]);
    expect(checkReleaseAssets([asset(files[0]), asset(files[0]), asset(files[1])], files)).toEqual([
      expect.stringContaining("2 assets named yaak_2026.10.0_amd64.AppImage"),
    ]);
  });
});

describe("release-env", () => {
  const version = JSON.parse(
    readFileSync(path.join(CLIENT_DIR, "tauri.conf.json"), "utf8"),
  ).version;

  function releaseEnv(tag, arch) {
    const dir = mkdtempSync(path.join(tmpdir(), "yaak-release-env-"));
    try {
      const env = path.join(dir, "env");
      const result = spawnSync(
        process.execPath,
        [SCRIPT, "release-env", "--tag", tag, "--arch", arch],
        {
          encoding: "utf8",
          env: { ...process.env, GITHUB_ENV: env },
        },
      );
      return {
        status: result.status,
        stderr: result.stderr,
        env: result.status === 0 ? readFileSync(env, "utf8") : "",
      };
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  }

  test.each(BOTH)(
    "writes the $arch names and update information for the stamped version",
    ({ arch, appImage }) => {
      const result = releaseEnv(`v${version}`, arch);
      expect(result.status).toBe(0);
      expect(result.env).toBe(
        [
          `YAAK_APPIMAGE=yaak_${version}_${appImage}.AppImage`,
          `YAAK_APPIMAGE_ZSYNC=yaak_${version}_${appImage}.AppImage.zsync`,
          `LDAI_UPDATE_INFORMATION=gh-releases-zsync|mountain-loop|yaak|latest|yaak_*_${appImage}.AppImage.zsync`,
          "",
        ].join("\n"),
      );
    },
  );

  test("refuses a tag that is not the version stamped into tauri.conf.json", () => {
    const result = releaseEnv("v1999.1.0", "x86_64");
    expect(result.status).toBe(1);
    expect(result.stderr).toContain("the tag is 1999.1.0");
  });

  test("refuses an architecture Yaak ships no AppImage for", () => {
    const result = releaseEnv(`v${version}`, "armhf");
    expect(result.status).toBe(1);
    expect(result.stderr).toContain('Unsupported AppImage architecture "armhf"');
  });
});

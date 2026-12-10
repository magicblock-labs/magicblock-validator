import { spawnSync } from "child_process";
import { accessSync, constants, realpathSync, statSync } from "fs";
import { arch, platform } from "os";
import path from "path";
import { VERSIONS } from "./getVersions";

type NativeBinary = "ephemeral-validator" | "magicblock";

const os = platform();
const windows = os === "win32" || os === "cygwin";

function executable(name: string): string {
  return windows ? `${name}.exe` : name;
}

function findPackagedBinary(name: NativeBinary): string | undefined {
  const target = windows ? "windows" : os;
  const binary = `@magicblock-labs/ephemeral-validator-${target}-${arch()}/bin/${executable(name)}`;
  try {
    return require.resolve(binary);
  } catch (cause) {
    if (
      !(cause instanceof Error) ||
      (cause as NodeJS.ErrnoException).code !== "MODULE_NOT_FOUND"
    ) {
      throw cause;
    }
    return undefined;
  }
}

export function findNativeBinary(name: NativeBinary): string {
  const packaged = findPackagedBinary(name);
  if (packaged) return packaged;

  const systemNames =
    name === "ephemeral-validator" ? ["magicblock-validator", name] : [name];
  const bin = findSystemBinary(systemNames);
  const version = VERSIONS.EPHEMERAL_VALIDATOR;
  const expected = `${systemNames[0]} ${version}`;
  if (!bin) {
    throw new Error(
      `Packaged ${name} not found. Install "${expected}" on PATH.`,
    );
  }

  const result = spawnSync(bin, ["--version"], {
    encoding: "utf8",
    env: { ...process.env, RUST_LOG: "off" },
    timeout: 5000,
  });
  const reported = result.stdout?.trim();
  // The validator's Clap parser lives in magicblock-config.
  const versionNames =
    name === "ephemeral-validator"
      ? [...systemNames, "magicblock-config"]
      : systemNames;
  if (
    result.status !== 0 ||
    !versionNames.some((binary) => reported === `${binary} ${version}`)
  ) {
    const actual =
      result.error?.message ||
      reported ||
      result.stderr?.trim() ||
      "no version reported";
    throw new Error(`Expected "${expected}" at ${bin}, got: ${actual}`);
  }
  return bin;
}

function findSystemBinary(names: string[]): string | undefined {
  for (const dir of process.env.PATH?.split(path.delimiter) ?? []) {
    for (const name of names) {
      const bin = path.resolve(dir, executable(name));
      try {
        // npx also puts the JavaScript wrapper's symlink on PATH.
        if (
          name === "ephemeral-validator" &&
          path.basename(realpathSync(bin)) === "ephemeralValidator.js"
        ) {
          continue;
        }
        if (!statSync(bin).isFile()) continue;
        accessSync(bin, constants.X_OK);
        return bin;
      } catch {
        continue;
      }
    }
  }
  return undefined;
}

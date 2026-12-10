import { arch, platform } from "os";

export function findPackagedBinary(name: "ephemeral-validator" | "magicblock"): string {
  const os = platform();
  const windows = os === "win32" || os === "cygwin";
  const target = windows ? "windows" : os;
  const binary = `@magicblock-labs/ephemeral-validator-${target}-${arch()}/bin/${name}${windows ? ".exe" : ""}`;
  try {
    return require.resolve(binary);
  } catch (cause) {
    throw new Error(`Could not find packaged binary ${binary}: ${cause}`);
  }
}

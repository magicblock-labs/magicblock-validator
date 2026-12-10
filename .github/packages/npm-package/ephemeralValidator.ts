#!/usr/bin/env node
import { spawn } from "child_process";
import { findNativeBinary } from "./nativeBinary";

function runWithForwardedExit(child: ReturnType<typeof spawn>): void {
  child.on("exit", (code: number | null, signal: NodeJS.Signals | null) => {
    if (signal) {
      process.kill(process.pid, signal);
    } else {
      process.exit(code ?? 1);
    }
  });

  process.on("SIGINT", () => {
    child.kill("SIGINT");
    child.kill("SIGTERM");
  });
}

function runEphemeralValidator(location: string): void {
  const args = process.argv.slice(2);
  const env = {
    ...process.env,
    RUST_LOG: process.env.RUST_LOG || "quiet",
  };
  const ephemeralValidator = spawn(location, args, { stdio: "inherit", env });
  runWithForwardedExit(ephemeralValidator);
}

try {
  runEphemeralValidator(findNativeBinary("ephemeral-validator"));
} catch (error) {
  console.error(error instanceof Error ? error.message : error);
  process.exitCode = 1;
}

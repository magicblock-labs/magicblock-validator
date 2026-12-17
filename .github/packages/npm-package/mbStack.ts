#!/usr/bin/env node
//
// mb-stack: boot the full local MagicBlock stack as one supervised process.
//
//   client -> query-filtering-service -> ephemeral-validator -> mb-test-validator
//             http PUBLIC / ws PUBLIC+1   http ER / ws ER+1       http BASE / ws BASE+1
//             (public entry)              (internal)              (internal, base L1)
//
// With --cranker, a hydra-cranker is supervised alongside them, pointed at the
// ephemeral-validator, so scheduled tasks actually fire locally.
//
// It spawns the existing sibling wrapper scripts (mbTestValidator.js,
// ephemeralValidator.js, queryFilteringService.js, hydraCranker.js).
//
import fs from "fs";
import { spawn, ChildProcess } from "child_process";
import { mkdtemp, rm, writeFile } from "fs/promises";
import http from "http";
import { tmpdir } from "os";
import path from "path";
import { parseStackArgs, vrfServiceConfigs } from "./mbStackConfig";
import { findNativeBinary } from "./nativeBinary";

const HOST = "127.0.0.1";

function port(envVar: string, fallback: number): number {
  const raw = process.env[envVar];
  if (!raw) return fallback;
  const parsed = Number(raw);
  if (!Number.isInteger(parsed) || parsed <= 0 || parsed > 65535) {
    console.error(`Invalid ${envVar}="${raw}", using default ${fallback}`);
    return fallback;
  }
  return parsed;
}

const PUBLIC_PORT = port("MB_STACK_PUBLIC_PORT", 6699);
const ER_PORT = port("MB_STACK_ER_PORT", 7799);
const BASE_PORT = port("MB_STACK_BASE_PORT", 8899);
// The cranker exposes no RPC — this is its Prometheus/health port, which is also
// what readiness is gated on.
const CRANKER_PORT = port("MB_STACK_CRANKER_PORT", 9797);
const ER_LISTEN = `${HOST}:${ER_PORT}`;
const EXTERNAL_REMOTES = process.env.MB_STACK_ER_REMOTES;
const EXTERNAL_BASE = Boolean(EXTERNAL_REMOTES || process.env.MBV_CHAINSYNC__HTTP);

type Provider = Record<string, string | number | boolean | null>;

// Figment expects inline table assignments, not JSON objects, in environment values.
function providerEnv(providers: Provider[]): string {
  const tables = providers.map((provider) => {
    const fields = Object.entries(provider)
      .filter(([, value]) => value !== null)
      .map(([key, value]) => `${JSON.stringify(key)}=${JSON.stringify(value)}`);
    return `{${fields.join(",")}}`;
  });
  return `[${tables.join(",")}]`;
}

// Explicit transport settings override the local base endpoints.
function chainSyncSettings() {
  const remotes = (EXTERNAL_REMOTES ?? "")
    .split(",").map((value) => value.trim()).filter(Boolean).map((value) => new URL(value));
  const http = remotes.filter((url) => ["http:", "https:"].includes(url.protocol));
  const websocket = remotes.filter((url) => ["ws:", "wss:"].includes(url.protocol));
  if (EXTERNAL_BASE &&
      ((!http.length && !process.env.MBV_CHAINSYNC__HTTP) ||
       (!websocket.length && !process.env.MBV_CHAINSYNC__WEBSOCKET) || !process.env.MBV_CHAINSYNC__GRPC)) {
    throw new Error("External base requires HTTP/WS URLs in MB_STACK_ER_REMOTES and MBV_CHAINSYNC__GRPC");
  }
  const httpUrls: string[] = process.env.MBV_CHAINSYNC__HTTP
    ? JSON.parse(process.env.MBV_CHAINSYNC__HTTP)
    : http.length ? http.map(String) : [`http://${HOST}:${BASE_PORT}`];
  const websocketProviders: (Provider & { url: string })[] = process.env.MBV_CHAINSYNC__WEBSOCKET
    ? JSON.parse(process.env.MBV_CHAINSYNC__WEBSOCKET)
    : (websocket.length ? websocket.map(String) : [`ws://${HOST}:${BASE_PORT + 1}`])
        .map((url) => ({ url, "max-connections": 4, "subs-per-connection": 1024 }));
  const grpcProviders: Provider[] = process.env.MBV_CHAINSYNC__GRPC
    ? JSON.parse(process.env.MBV_CHAINSYNC__GRPC)
    : [{ endpoint: `http://${HOST}:${BASE_PORT + 2}`, "duplication-delay": "1s" }];
  return {
    env: {
      MBV_CHAINSYNC__HTTP: JSON.stringify(httpUrls),
      MBV_CHAINSYNC__WEBSOCKET: providerEnv(websocketProviders),
      MBV_CHAINSYNC__GRPC: providerEnv(grpcProviders),
    },
    baseRemotes: EXTERNAL_BASE
      ? [...httpUrls, ...websocketProviders.map(({ url }) => url)].join(",")
      : undefined,
  };
}

interface Service {
  name: string;
  script: string;
  args: string[];
  // RPC port to poll for readiness before starting the next service.
  healthPort?: number;
  // Validator RPCs must report getHealth=ok before dependents can safely start.
  requireRpcHealth?: boolean;
  // Optional account that must be visible through RPC before dependents start.
  requiredAccount?: string;
  // Optional child-output marker that must appear before dependents start.
  readyOutput?: RegExp;
  // What to print once the service is up. Defaults to the RPC/WS pair implied by
  // `healthPort`; services that serve something else say so themselves.
  endpoints?: string;
  // Short label + ANSI color used to prefix this service's log lines so the
  // three interleaved outputs stay readable.
  tag: string;
  color: string;
  extraEnv?: NodeJS.ProcessEnv;
}

const RESET = "\x1b[0m";
const useColor = process.stdout.isTTY === true;
const BOLD = "\x1b[1m";
const DIM = "\x1b[2m";
const GREEN = "\x1b[32m";
const CYAN = "\x1b[36m";
const MAGENTA = "\x1b[35m";
const YELLOW = "\x1b[33m";

function color(text: string, ansi: string): string {
  return useColor ? `${ansi}${text}${RESET}` : text;
}

function svcColor(name: string): string {
  return SERVICES.find((svc) => svc.name === name)?.color ?? RESET;
}

const CLI_ARGS = process.argv.slice(2);

// `--cranker` is mb-stack's own flag: it adds the hydra-cranker to the stack.
const WITH_CRANKER = CLI_ARGS.includes("--cranker");

const CRANKER_KEYPAIR = process.env.MB_STACK_CRANKER_KEYPAIR;

if (WITH_CRANKER && !CRANKER_KEYPAIR) {
  console.error(
    "--cranker requires MB_STACK_CRANKER_KEYPAIR: a keypair file path, a 64-byte\n" +
      "JSON array, or a base58 keypair. It receives the per-trigger tips,\n" +
      "so the account must be delegated (cranker handles the delegation).",
  );
  process.exit(1);
}

// Extra CLI args passed to `mb-stack` are forwarded to the mb-test-validator
// (base L1), which appends them to solana-test-validator — the service operators
// most often need to customize (extra --bpf-program / --account / --clone / --reset).
// They are appended after mb-stack's own base args, so on last-wins flags the
// user's value takes priority. (Use MB_STACK_BASE_PORT instead of --rpc-port,
// which solana-test-validator rejects if given twice.)
const {
  enableVrf,
  enableErVrf,
  passthroughArgs: PASSTHROUGH_ARGS,
} = parseStackArgs(process.argv.slice(2));

// Ordered: base L1 first, then ER (which clones from base), then the public
// query-filtering-service front (which forwards to the ER).
const SERVICES: Service[] = [
  {
    name: "mb-test-validator (base L1)",
    script: "mbTestValidator.js",
    args: ["--rpc-port", String(BASE_PORT), ...PASSTHROUGH_ARGS],
    healthPort: BASE_PORT,
    requiredAccount: "DELeGGvXpWV2fqJUhqcF5ZSYMS4JTLjteaAMARRSaeSh",
    readyOutput: /^JSON RPC URL:/,
    tag: "base",
    color: "\x1b[36m", // cyan
  },
  {
    name: "ephemeral-validator",
    script: "ephemeralValidator.js",
    args: ["--listen", ER_LISTEN],
    healthPort: ER_PORT,
    tag: "er",
    color: "\x1b[32m", // green
  },
  {
    name: "query-filtering-service",
    script: "queryFilteringService.js",
    args: [
      "--listen-addr",
      `${HOST}:${PUBLIC_PORT}`,
      "--listen-addr-ws",
      `${HOST}:${PUBLIC_PORT + 1}`,
      "--ephemeral-url",
      `http://${HOST}:${ER_PORT}`,
      "--ephemeral-url-ws",
      `ws://${HOST}:${ER_PORT + 1}`,
    ],
    healthPort: PUBLIC_PORT,
    requireRpcHealth: false,
    tag: "qfs",
    color: "\x1b[35m", // magenta
  },
  {
    name: "hydra-cranker",
    script: "hydraCranker.js",
    // --ephemeral targets hydra's ephemeral-rollup program (the one the ER's
    // task scheduler creates cranks against) rather than the base-layer one.
    // --ws-url is explicit because the cranker would otherwise derive it from
    // --rpc-url, and the ER serves WS on RPC port + 1.
    args: [
      "--ephemeral",
      "--rpc-url",
      `http://${HOST}:${ER_PORT}`,
      "--ws-url",
      `ws://${HOST}:${ER_PORT + 1}`,
      "--prometheus-port",
      String(CRANKER_PORT),
    ],
    healthPort: CRANKER_PORT,
    requireRpcHealth: false,
    endpoints: `metrics http://${HOST}:${CRANKER_PORT}/metrics`,
    tag: "crank",
    color: "\x1b[33m", // yellow
    // Passed via env rather than argv so the secret stays out of `ps` output.
    extraEnv: { HYDRA_CRANKER_KEYPAIR: CRANKER_KEYPAIR },
  },
];

const readyOutputSeen = new Set<string>();
const ERROR_LINE_RE = /\b(error|failed|fatal|panic|panicked)\b/i;

// Monitor child output without echoing normal logs. Readiness markers still need
// to be observed, and error lines are surfaced with a service prefix.
function monitorOutput(stream: NodeJS.ReadableStream, svc: Service): void {
  const prefix = useColor
    ? `${svc.color}${svc.tag}${RESET} | `
    : `${svc.tag} | `;
  const handleLine = (line: string) => {
    if (svc.readyOutput?.test(line)) readyOutputSeen.add(svc.name);
    if (ERROR_LINE_RE.test(line)) {
      process.stderr.write(prefix + line + "\n");
    }
  };

  let buf = "";
  stream.setEncoding("utf8");
  stream.on("data", (chunk: string) => {
    buf += chunk;
    let nl: number;
    while ((nl = buf.indexOf("\n")) >= 0) {
      handleLine(buf.slice(0, nl));
      buf = buf.slice(nl + 1);
    }
  });
  stream.on("end", () => {
    if (buf.length > 0) {
      handleLine(buf);
    }
  });
}

const children: { name: string; child: ChildProcess }[] = [];
let shuttingDown = false;

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function postRpc(
  healthPort: number,
  method: string,
  params: unknown[] = [],
): Promise<unknown | null> {
  return new Promise((resolve) => {
    let settled = false;
    const finish = (result: unknown | null) => {
      if (settled) return;
      settled = true;
      resolve(result);
    };

    const body = JSON.stringify({
      jsonrpc: "2.0",
      id: 1,
      method,
      params,
    });
    const req = http.request(
      {
        host: HOST,
        port: healthPort,
        path: "/",
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "Content-Length": Buffer.byteLength(body),
        },
        timeout: 2000,
      },
      (res) => {
        let responseBody = "";
        res.setEncoding("utf8");
        res.on("data", (chunk: string) => {
          responseBody += chunk;
        });
        res.on("end", () => {
          try {
            const payload = JSON.parse(responseBody) as { result?: unknown };
            finish(payload.result ?? null);
          } catch {
            finish(null);
          }
        });
      },
    );
    req.on("error", () => finish(null));
    req.on("timeout", () => {
      req.destroy();
      finish(null);
    });
    req.write(body);
    req.end();
  });
}

function pingPort(healthPort: number): Promise<boolean> {
  return new Promise((resolve) => {
    const req = http.request(
      {
        host: HOST,
        port: healthPort,
        path: "/",
        method: "POST",
        timeout: 2000,
      },
      (res) => {
        res.resume();
        resolve(true);
      },
    );
    req.on("error", () => resolve(false));
    req.on("timeout", () => {
      req.destroy();
      resolve(false);
    });
    req.end();
  });
}

// Poll JSON-RPC getHealth until validator RPCs report `ok`. The base
// validator also waits for solana-test-validator's own readiness line because
// Agave can answer health checks before that startup gate has completed.
async function pingHealth(
  healthPort: number,
  requireRpcHealth: boolean,
  requiredAccount?: string,
): Promise<boolean> {
  if (!requireRpcHealth) return pingPort(healthPort);

  const health = await postRpc(healthPort, "getHealth");
  if (health !== "ok") return false;

  if (!requiredAccount) return true;
  const account = (await postRpc(healthPort, "getAccountInfo", [
    requiredAccount,
    { encoding: "base64", commitment: "confirmed" },
  ])) as { context: { slot: number }; value: unknown } | null;
  // A genesis program can be visible as an account before it can execute.
  return Boolean(account?.context?.slot && account.value);
}

async function waitForHealth(svc: Service, timeoutMs = 120000): Promise<void> {
  const { name, healthPort } = svc;
  if (healthPort === undefined) {
    throw new Error(`${name} has no healthPort to poll`);
  }
  const requireRpcHealth = svc.requireRpcHealth ?? true;
  const waitForReadyOutput = svc.readyOutput !== undefined;
  const endpoints =
    svc.endpoints ??
    `${color("rpc", DIM)} http://${HOST}:${healthPort}, ${color(
      "ws",
      DIM,
    )} ws://${HOST}:${healthPort + 1}`;

  const start = Date.now();
  while (Date.now() - start < timeoutMs) {
    if (shuttingDown) return;
    const outputReady = !waitForReadyOutput || readyOutputSeen.has(name);
    if (
      outputReady &&
      (await pingHealth(healthPort, requireRpcHealth, svc.requiredAccount))
    ) {
      console.log(
        `${color("✔", GREEN)} ${color(name, svcColor(name))} ready: ${endpoints}`,
      );
      return;
    }
    await sleep(500);
  }
  throw new Error(
    `${name} did not become healthy on ${HOST}:${healthPort} within ${timeoutMs}ms`,
  );
}

// Each service is a wrapper script (node) that in turn spawns the real binary
// (a grandchild). Killing only the direct child would orphan that grandchild, so
// every service is spawned `detached` as its own process-group leader and we
// signal the whole group (negative pid) to bring the entire subtree down.
function killGroup(child: ChildProcess, signal: NodeJS.Signals): void {
  if (child.pid === undefined) return;
  if (child.exitCode !== null || child.signalCode !== null) return;
  try {
    process.kill(-child.pid, signal);
  } catch {
    // Group already gone (ESRCH) — nothing to do.
  }
}

function shutdown(code: number): void {
  if (shuttingDown) return;
  shuttingDown = true;
  process.exitCode = code;
  for (const { child } of children) {
    killGroup(child, "SIGTERM");
  }
  // Give children a moment to exit cleanly, then force exit.
  setTimeout(() => process.exit(code), 5000).unref();
}

function startService(svc: Service): ChildProcess {
  const scriptPath = path.join(__dirname, svc.script);
  const child = spawn(process.execPath, [scriptPath, ...svc.args], {
    // Capture stdout/stderr so readiness markers can be observed and error
    // lines can be surfaced without forwarding noisy subprocess logs.
    stdio: ["ignore", "pipe", "pipe"],
    detached: true,
    env: { ...process.env, ...svc.extraEnv },
  });
  if (child.stdout) monitorOutput(child.stdout, svc);
  if (child.stderr) monitorOutput(child.stderr, svc);
  children.push({ name: svc.name, child });

  child.on("exit", (code, signal) => {
    if (shuttingDown) return;
    console.error(
      `\n✖ ${svc.name} exited unexpectedly (code=${code}, signal=${signal}). Shutting down the stack.`,
    );
    shutdown(code ?? 1);
  });
  child.on("error", (err) => {
    if (shuttingDown) return;
    console.error(`\n✖ Failed to start ${svc.name}: ${err.message}`);
    shutdown(1);
  });

  return child;
}

async function setupLocalValidator(chainsync: NodeJS.ProcessEnv): Promise<void> {
  const bin = findNativeBinary("magicblock");
  const dir = await mkdtemp(path.join(tmpdir(), "mb-stack-"));
  const env = { ...process.env, ...chainsync };
  // Match the leader's explicit listen flag without changing its identity overrides.
  for (const key of Object.keys(env)) {
    if (key.toUpperCase() === "MBV_APERTURE__LISTEN") {
      delete env[key];
    }
  }
  try {
    const config = path.join(dir, "leader.toml");
    await writeFile(
      config,
      `[aperture]\nlisten = ${JSON.stringify(ER_LISTEN)}\n`,
    );
    if (shuttingDown) return;
    const child = spawn(bin, ["setup-validator", "--config", config], {
      detached: true,
      env,
      stdio: ["ignore", "inherit", "inherit"],
    });
    children.push({ name: "validator setup", child });
    try {
      await new Promise<void>((resolve, reject) => {
        child.once("error", reject);
        child.once("close", (code, signal) => {
          if (code === 0) resolve();
          else reject(new Error(`Local validator setup failed (${signal ?? `exit ${code}`})`));
        });
      });
    } finally {
      children.splice(children.findIndex((entry) => entry.child === child), 1);
    }
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}

function printSummary(): void {
  console.log("");
  console.log(color("MagicBlock stack is ready.", `${BOLD}`));
  if (EXTERNAL_BASE) {
    console.log(`${color("Base chain:", CYAN)}             ${EXTERNAL_REMOTES ?? process.env.MBV_CHAINSYNC__HTTP}`);
  }
  if (WITH_CRANKER) {
    console.log(
      `${color("Cranker:", CYAN)}                firing ephemeral hydra cranks on the ER`,
    );
  }
  console.log(color("Stop: press Ctrl-C to shut down all nodes.", DIM));
  console.log("");
}

async function main(): Promise<void> {
  process.on("SIGINT", () => shutdown(0));
  process.on("SIGTERM", () => shutdown(0));

  const { env: chainsync, baseRemotes } = chainSyncSettings();
  const vrfServices: Service[] = vrfServiceConfigs(
    enableVrf,
    enableErVrf,
    HOST,
    BASE_PORT,
    ER_PORT,
    baseRemotes,
  ).map((service) => ({
    ...service,
    script: "vrfOracle.js",
    color: YELLOW,
  }));

  // When the ER points at an external base, the local base validator is unused —
  // skip it so we don't boot an idle validator.
  const coreServices = SERVICES.filter((s) => {
    if (s.script === "mbTestValidator.js")
      return !EXTERNAL_BASE;
    if (s.script === "hydraCranker.js") return WITH_CRANKER;
    return true;
  });
  const er = coreServices.find((service) => service.script === "ephemeralValidator.js")!;
  er.extraEnv = { ...er.extraEnv, ...chainsync };
  const base = coreServices.find((service) => service.script === "mbTestValidator.js");
  let pluginDir: string | undefined;
  if (base) {
    const libpath = process.env.MB_STACK_GEYSER_PLUGIN;
    if (!libpath || !fs.existsSync(libpath)) {
      throw new Error("Set MB_STACK_GEYSER_PLUGIN to a Yellowstone plugin that matches the installed solana-test-validator");
    }
    pluginDir = fs.mkdtempSync(path.join(tmpdir(), "mb-stack-"));
    const config = path.join(pluginDir, "geyser.json");
    fs.writeFileSync(config, JSON.stringify({ libpath: path.resolve(libpath), grpc: { listen: [{ address: `${HOST}:${BASE_PORT + 2}` }] } }));
    base.args.push("--geyser-plugin-config", config);
    process.on("exit", () => fs.rmSync(pluginDir!, { recursive: true, force: true }));
  }
  const services = [
    ...coreServices.slice(0, -1),
    ...vrfServices,
    coreServices[coreServices.length - 1],
  ];

  for (const svc of services) {
    if (svc.script === "ephemeralValidator.js" && !EXTERNAL_BASE) {
      await setupLocalValidator(chainsync);
      if (shuttingDown) return;
    }
    startService(svc);
    if (svc.healthPort === undefined) {
      console.log(`${color("✔", GREEN)} ${color(svc.name, svc.color)} started`);
      continue;
    }
    await waitForHealth(svc);
    if (shuttingDown) return;
  }

  printSummary();
}

main().catch((err) => {
  console.error(err instanceof Error ? err.message : err);
  shutdown(1);
});

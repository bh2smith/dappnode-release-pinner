// Runs the Action against a fake pinning service that also stands in for the
// GitHub OIDC token endpoint.

import { mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";

import {
  afterAll,
  afterEach,
  beforeAll,
  beforeEach,
  expect,
  test,
  vi,
} from "vitest";

import type { Step } from "./api.js";
import { run } from "./main.js";

const CID = "bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi";
const AUDIENCE = "https://pinner.example.invalid";
const OIDC_TOKEN = "fake.oidc.token";

interface Received {
  method: string;
  url: string;
  authorization: string | undefined;
  body: string;
}

let received: Received[] = [];
let reply: { status: number; body: string } = { status: 500, body: "" };
let baseUrl = "";
let dir = "";

const server = createServer((req, res) => {
  const chunks: Buffer[] = [];
  req.on("data", (chunk: Buffer) => chunks.push(chunk));
  req.on("end", () => {
    received.push({
      method: req.method ?? "",
      url: req.url ?? "",
      authorization: req.headers.authorization,
      body: Buffer.concat(chunks).toString("utf8"),
    });
    if (req.url?.startsWith("/oidc")) {
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ value: OIDC_TOKEN }));
      return;
    }
    res.writeHead(reply.status, { "Content-Type": "application/json" });
    res.end(reply.body);
  });
});

beforeAll(async () => {
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  baseUrl = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
  dir = mkdtempSync(join(tmpdir(), "pinner-action-"));
  // @actions/core caches the summary path after the first write, so it stays fixed.
  vi.stubEnv("GITHUB_STEP_SUMMARY", join(dir, "summary.md"));
});

afterAll(() => server.close());

beforeEach(() => {
  received = [];
  writeFileSync(join(dir, "summary.md"), "");
  writeFileSync(join(dir, "output"), "");
  vi.stubEnv("GITHUB_STEP_SUMMARY", join(dir, "summary.md"));
  vi.stubEnv("GITHUB_OUTPUT", join(dir, "output"));
  vi.stubEnv("ACTIONS_ID_TOKEN_REQUEST_URL", `${baseUrl}/oidc?api-version=2.0`);
  vi.stubEnv("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "runtime-token");
  setInputs({
    "release-id": "123456",
    tag: "v0.6.1",
    package: "example.public.dappnode.eth",
    architecture: "linux/amd64",
    "service-url": `${baseUrl}/`,
    audience: AUDIENCE,
  });
  process.exitCode = undefined;
});

afterEach(() => {
  vi.unstubAllEnvs();
  process.exitCode = undefined;
});

function setInputs(inputs: Record<string, string>): void {
  for (const [name, value] of Object.entries(inputs)) {
    vi.stubEnv(`INPUT_${name.replaceAll(" ", "_").toUpperCase()}`, value);
  }
}

function respond(status: number, body: unknown): void {
  reply = {
    status,
    body: typeof body === "string" ? body : JSON.stringify(body),
  };
}

/** Parses the GITHUB_OUTPUT file, which uses heredoc blocks. */
function outputs(): Record<string, string> {
  const text = readFileSync(join(dir, "output"), "utf8");
  const result: Record<string, string> = {};
  for (const match of text.matchAll(/^([\w-]+)<<(\S+)\n([\s\S]*?)\n\2$/gm)) {
    result[match[1] as string] = match[3] as string;
  }
  return result;
}

function summary(): string {
  return readFileSync(join(dir, "summary.md"), "utf8");
}

function pinRequests(): Received[] {
  return received.filter((r) => !r.url.startsWith("/oidc"));
}

const success = {
  cid: CID,
  ipfs_path: `/ipfs/${CID}`,
  installer_link: `http://my.dappnode/installer/public/%2Fipfs%2F${CID}`,
};

test("pins the exact release and outputs the CID, path and installer link", async () => {
  respond(200, success);
  await run();

  expect(process.exitCode).toBeUndefined();
  const oidc = received.find((r) => r.url.startsWith("/oidc"));
  expect(new URL(oidc?.url ?? "", baseUrl).searchParams.get("audience")).toBe(
    AUDIENCE,
  );

  const pins = pinRequests();
  expect(pins).toHaveLength(1);
  expect(pins[0]?.method).toBe("POST");
  expect(pins[0]?.url).toBe("/v1/pins");
  expect(pins[0]?.authorization).toBe(`Bearer ${OIDC_TOKEN}`);
  // The release ID travels as a number, and no repository is sent.
  expect(JSON.parse(pins[0]?.body ?? "")).toStrictEqual({
    release_id: 123456,
    tag: "v0.6.1",
    package: "example.public.dappnode.eth",
    architecture: "linux/amd64",
  });

  expect(outputs()).toStrictEqual({
    cid: CID,
    "ipfs-path": `/ipfs/${CID}`,
    "installer-link": `http://my.dappnode/installer/public/%2Fipfs%2F${CID}`,
  });
  expect(summary()).toContain(`/ipfs/${CID}`);
  expect(summary()).toContain(
    `href="http://my.dappnode/installer/public/%2Fipfs%2F${CID}"`,
  );
});

test("keeps a path in the service URL", async () => {
  setInputs({ "service-url": `${baseUrl}/pinner` });
  respond(200, success);
  await run();
  expect(pinRequests()[0]?.url).toBe("/pinner/v1/pins");
});

const steps: [Step, boolean][] = [
  ["authenticate", false],
  ["authorize", true],
  ["fetch", false],
  ["verify", true],
  ["capacity", true],
  ["pin", false],
  ["record", false],
  ["not_found", false],
];

test.each(steps)("fails the job at step %s", async (step, operatorAction) => {
  const message = `${step} went wrong <here>`;
  respond(step === "authenticate" ? 401 : 422, {
    step,
    message,
    operator_action: operatorAction,
  });
  await run();

  expect(process.exitCode).toBe(1);
  expect(pinRequests()).toHaveLength(1);
  expect(outputs()).toStrictEqual({ "failed-step": step });
  expect(summary()).toContain(`<code>${step}</code>`);
  expect(summary()).toContain(`${step} went wrong &lt;here&gt;`);
  expect(summary()).toContain(
    operatorAction
      ? "An operator must change"
      : "Rerunning this job may succeed",
  );
});

test.each(["latest", "", "0", "12a", "1.5", "-3", "99999999999999999999"])(
  "refuses release-id %j without contacting anything",
  async (releaseId) => {
    setInputs({ "release-id": releaseId });
    await run();
    expect(process.exitCode).toBe(1);
    expect(received).toHaveLength(0);
    expect(outputs()).toStrictEqual({ "failed-step": "input" });
  },
);

test.each(["http://pinner.example.invalid", "ftp://127.0.0.1/", "not a url"])(
  "refuses service-url %j before requesting a token",
  async (serviceUrl) => {
    setInputs({ "service-url": serviceUrl });
    await run();
    expect(process.exitCode).toBe(1);
    expect(received).toHaveLength(0);
    expect(outputs()).toStrictEqual({ "failed-step": "input" });
  },
);

test("reports a missing id-token permission at step token", async () => {
  vi.stubEnv("ACTIONS_ID_TOKEN_REQUEST_URL", "");
  await run();
  expect(process.exitCode).toBe(1);
  expect(pinRequests()).toHaveLength(0);
  expect(outputs()).toStrictEqual({ "failed-step": "token" });
});

test.each([
  [
    "a doubly encoded link",
    {
      ...success,
      installer_link: `http://my.dappnode/installer/public/%252Fipfs%252F${CID}`,
    },
  ],
  [
    "an unencoded link",
    {
      ...success,
      installer_link: `http://my.dappnode/installer/public//ipfs/${CID}`,
    },
  ],
  [
    "a link to another CID",
    {
      ...success,
      installer_link: "http://my.dappnode/installer/public/%2Fipfs%2Fbafyother",
    },
  ],
  ["a path to another CID", { ...success, ipfs_path: "/ipfs/bafyother" }],
  [
    "a non-http link",
    { ...success, installer_link: `javascript:alert(1)//%2Fipfs%2F${CID}` },
  ],
  [
    "a CID with a slash",
    {
      cid: "bafy/x",
      ipfs_path: "/ipfs/bafy/x",
      installer_link: "http://h/%2Fipfs%2Fbafy/x",
    },
  ],
])("rejects a success response with %s", async (_, body) => {
  respond(200, body);
  await run();
  expect(process.exitCode).toBe(1);
  expect(outputs()).toStrictEqual({ "failed-step": "request" });
});

test("reports an error body that is not from the service at step request", async () => {
  respond(502, "<html>Bad Gateway</html>");
  await run();
  expect(process.exitCode).toBe(1);
  expect(outputs()).toStrictEqual({ "failed-step": "request" });
  expect(summary()).toContain("502");
});

test("reports an unreachable service at step request", async () => {
  setInputs({ "service-url": "http://127.0.0.1:1/" });
  await run();
  expect(process.exitCode).toBe(1);
  expect(outputs()).toStrictEqual({ "failed-step": "request" });
});

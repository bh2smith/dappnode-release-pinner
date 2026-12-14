import * as http from "node:http";
import * as https from "node:https";

import * as core from "@actions/core";

import { PINS_PATH } from "./api.js";
import type { ErrorResponse, PinRequest, PinResponse, Step } from "./api.js";

const STEPS: readonly Step[] = [
  "authenticate",
  "authorize",
  "fetch",
  "verify",
  "capacity",
  "pin",
  "record",
  "not_found",
];

/** Where a failure happened: a service step, or one of the Action's own. */
type FailedStep = Step | "input" | "token" | "request";

class PinError extends Error {
  constructor(
    readonly step: FailedStep,
    message: string,
    readonly operatorAction = false,
  ) {
    super(message);
  }
}

/**
 * Requests one pin for the exact release in the inputs. The Action only talks
 * to the pinning service: it never queries or changes the GitHub release.
 */
export async function run(): Promise<void> {
  try {
    const { serviceUrl, audience, request } = readInputs();
    let token: string;
    try {
      token = await core.getIDToken(audience);
    } catch (error) {
      throw new PinError(
        "token",
        `could not get a GitHub OIDC token (does the job have id-token: write?): ${errorMessage(error)}`,
      );
    }
    core.info(
      `Requesting a pin for ${request.package} ${request.tag} (${request.architecture}), release ${request.release_id}`,
    );
    const pin = await requestPin(serviceUrl, token, request);
    core.setOutput("cid", pin.cid);
    core.setOutput("ipfs-path", pin.ipfs_path);
    core.setOutput("installer-link", pin.installer_link);
    core.info(`Pinned ${pin.ipfs_path}`);
    core.info(`Installer link: ${pin.installer_link}`);
    await core.summary
      .addHeading(`Pinned ${request.package} ${request.tag}`, 2)
      .addTable([
        [
          { data: "CID", header: true },
          { data: "IPFS path", header: true },
          { data: "Installer link", header: true },
        ],
        [
          code(pin.cid),
          code(pin.ipfs_path),
          `<a href="${escapeHtml(pin.installer_link)}">${escapeHtml(pin.installer_link)}</a>`,
        ],
      ])
      .write();
  } catch (error) {
    const failure =
      error instanceof PinError
        ? error
        : new PinError("request", errorMessage(error));
    core.setOutput("failed-step", failure.step);
    const advice = failure.operatorAction
      ? "An operator must change the release, the service configuration or the node before a retry can succeed."
      : "Rerunning this job may succeed.";
    await core.summary
      .addHeading("Pin failed", 2)
      .addRaw(
        `<p>Step ${code(failure.step)}: ${escapeHtml(failure.message)}</p>`,
      )
      .addRaw(`<p>${advice} The published release is unchanged.</p>`)
      .write();
    core.setFailed(
      `Pin failed at step "${failure.step}": ${failure.message}. ${advice}`,
    );
  }
}

function input(name: string): string {
  const value = core.getInput(name);
  if (!value) throw new PinError("input", `input ${name} is required`);
  return value;
}

function readInputs(): {
  serviceUrl: URL;
  audience: string;
  request: PinRequest;
} {
  const releaseId = input("release-id");
  // An exact, positive release ID; anything else, such as "latest", is refused.
  if (
    !/^[1-9]\d*$/.test(releaseId) ||
    !Number.isSafeInteger(Number(releaseId))
  ) {
    throw new PinError(
      "input",
      `release-id must be a numeric release ID, got "${releaseId}"`,
    );
  }
  const rawUrl = input("service-url");
  let serviceUrl: URL;
  try {
    serviceUrl = new URL(rawUrl);
  } catch {
    throw new PinError("input", `service-url is not a URL: "${rawUrl}"`);
  }
  // The request carries an OIDC token, so it must not cross a network in the clear.
  const loopback = ["localhost", "127.0.0.1", "[::1]"].includes(
    serviceUrl.hostname,
  );
  if (
    serviceUrl.protocol !== "https:" &&
    !(serviceUrl.protocol === "http:" && loopback)
  ) {
    throw new PinError("input", `service-url must use https, got "${rawUrl}"`);
  }
  serviceUrl.pathname = serviceUrl.pathname.replace(/\/+$/, "") + PINS_PATH;
  return {
    serviceUrl,
    audience: input("audience"),
    request: {
      release_id: Number(releaseId),
      tag: input("tag"),
      package: input("package"),
      architecture: input("architecture"),
    },
  };
}

async function requestPin(
  url: URL,
  token: string,
  request: PinRequest,
): Promise<PinResponse> {
  let status: number;
  let text: string;
  try {
    ({ status, text } = await post(url, token, JSON.stringify(request)));
  } catch (error) {
    throw new PinError(
      "request",
      `could not reach the pinning service: ${errorMessage(error)}`,
    );
  }
  const body = parseJson(text);
  if (status < 200 || status > 299) {
    if (isErrorResponse(body)) {
      throw new PinError(body.step, body.message, body.operator_action);
    }
    throw new PinError(
      "request",
      `the service answered ${status}: ${excerpt(text)}`,
    );
  }
  if (!isPinResponse(body)) {
    throw new PinError(
      "request",
      `unexpected response from the service: ${excerpt(text)}`,
    );
  }
  return body;
}

/**
 * Sends the pin request with node:http(s) instead of fetch, whose 300-second
 * header timeout is shorter than pinning a large bundle can take. The job's
 * timeout-minutes bounds the wait instead.
 */
function post(
  url: URL,
  token: string,
  body: string,
): Promise<{ status: number; text: string }> {
  const send = url.protocol === "https:" ? https.request : http.request;
  return new Promise((resolve, reject) => {
    const req = send(
      url,
      {
        method: "POST",
        headers: {
          Authorization: `Bearer ${token}`,
          "Content-Type": "application/json",
          Accept: "application/json",
        },
      },
      (res) => {
        const chunks: Buffer[] = [];
        res.on("data", (chunk: Buffer) => chunks.push(chunk));
        res.on("error", reject);
        res.on("end", () =>
          resolve({
            status: res.statusCode ?? 0,
            text: Buffer.concat(chunks).toString("utf8"),
          }),
        );
      },
    );
    req.on("error", reject);
    req.end(body);
  });
}

function isErrorResponse(body: unknown): body is ErrorResponse {
  if (typeof body !== "object" || body === null) return false;
  const { step, message, operator_action } = body as Record<string, unknown>;
  return (
    STEPS.includes(step as Step) &&
    typeof message === "string" &&
    typeof operator_action === "boolean"
  );
}

/**
 * Accepts only a response whose path and link both name the CID, with
 * `/ipfs/<CID>` encoded exactly once at the end of the link.
 */
function isPinResponse(body: unknown): body is PinResponse {
  if (typeof body !== "object" || body === null) return false;
  const { cid, ipfs_path, installer_link } = body as Record<string, unknown>;
  if (typeof cid !== "string" || !/^[A-Za-z0-9]+$/.test(cid)) return false;
  if (ipfs_path !== `/ipfs/${cid}`) return false;
  if (
    typeof installer_link !== "string" ||
    !installer_link.endsWith(`%2Fipfs%2F${cid}`)
  ) {
    return false;
  }
  try {
    return ["http:", "https:"].includes(new URL(installer_link).protocol);
  } catch {
    return false;
  }
}

function parseJson(text: string): unknown {
  try {
    return JSON.parse(text);
  } catch {
    return undefined;
  }
}

function excerpt(text: string): string {
  const trimmed = text.trim();
  if (!trimmed) return "(empty body)";
  return trimmed.length > 200 ? `${trimmed.slice(0, 200)}…` : trimmed;
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function code(text: string): string {
  return `<code>${escapeHtml(text)}</code>`;
}

function escapeHtml(text: string): string {
  return text
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
}

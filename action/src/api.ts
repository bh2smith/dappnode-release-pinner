// The pin API contract. Mirrors service/src/api.rs; see docs/api.md.

export const PINS_PATH = "/v1/pins";

export interface PinRequest {
  release_id: number;
  tag: string;
  package: string;
  architecture: string;
}

export interface PinResponse {
  cid: string;
  ipfs_path: string;
  installer_link: string;
}

export interface PinnedFile {
  name: string;
  size: number;
  sha256: string;
}

export interface StatusResponse extends PinResponse {
  release_id: number;
  files: PinnedFile[];
}

export type Step =
  | "authenticate"
  | "authorize"
  | "fetch"
  | "verify"
  | "capacity"
  | "pin"
  | "record"
  | "not_found";

export interface ErrorResponse {
  step: Step;
  message: string;
  operator_action: boolean;
}

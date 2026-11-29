/**
 * Account sign-in/sign-out flows and Antigravity runtime/catalog management endpoints.
 * Kept separate from harness.ts so account management changes stay decoupled from the session store.
 */
import { call } from "./agents-list";
import type { Account, AccountFlow } from "./wire";

export interface LoginOptions {
  /** Google Cloud project (required for Antigravity Gemini Enterprise, optional for Agent Platform). */
  project?: string;
  /** Google Cloud location (required for Antigravity Gemini Enterprise, optional for Agent Platform). */
  location?: string;
}

export type AntigravityInstallPhase = "idle" | "downloading" | "extracting" | "verifying" | "succeeded" | "failed";

/** Matches `crate::harness::agy_install::State`. */
export interface AntigravityInstallState {
  operation: string | null;
  phase: AntigravityInstallPhase;
  downloaded_bytes: number;
  version: string | null;
  installed_version: string | null;
  message: string | null;
}

export interface RefreshAntigravityModelsResult {
  harness: string;
  target: string;
}

/** Start signing a harness in on a machine, forwarding optional GCP project/location when provided. */
export function login(target: string, kind: string, method: string, opts?: LoginOptions): Promise<AccountFlow> {
  const project = opts?.project?.trim();
  const location = opts?.location?.trim();
  const body: Record<string, string> = { target, kind, method };
  if (project) body.project = project;
  if (location) body.location = location;
  return call<AccountFlow>("POST", "/api/accounts/login", body);
}

/** Read managed Antigravity (`agy`) installation status on a machine ("local" or "agent:<machine>"). */
export function antigravityInstallStatus(target: string): Promise<AntigravityInstallState> {
  return call<AntigravityInstallState>("GET", `/api/harness/installs/antigravity?target=${encodeURIComponent(target)}`);
}

/** Start or update the managed Antigravity (`agy`) installation on a machine. */
export function installAntigravity(target: string): Promise<AntigravityInstallState> {
  return call<AntigravityInstallState>("POST", "/api/harness/installs/antigravity", { target });
}

/** Refresh Antigravity's model catalog on a machine. */
export function refreshAntigravityModels(target: string): Promise<RefreshAntigravityModelsResult> {
  return call<RefreshAntigravityModelsResult>("POST", "/api/harness/models/antigravity", { target });
}

export const accountsApi = {
  /** Every harness's account on a machine ("local" or "agent:<machine>"). */
  list: (target: string) => call<Account[]>("GET", `/api/accounts?target=${encodeURIComponent(target)}`),
  login,
  flow: (id: string) => call<AccountFlow>("GET", `/api/accounts/flows/${encodeURIComponent(id)}`),
  /** What a flow asks for (the page's code, redirect URL, or an API key): in the body only, never in a URL. */
  input: (id: string, text: string) => call<void>("POST", `/api/accounts/flows/${encodeURIComponent(id)}/input`, { text }),
  cancel: (id: string) => call<void>("DELETE", `/api/accounts/flows/${encodeURIComponent(id)}`),
  /** Signs out at once: the flow comes back finished, with the account as it is now. */
  logout: (target: string, kind: string) => call<AccountFlow>("POST", "/api/accounts/logout", { target, kind }),
  antigravityInstallStatus,
  installAntigravity,
  refreshAntigravityModels,
};

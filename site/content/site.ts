// Site-wide constants: one place for every outbound URL.

/**
 * Where "Request an invite" goes. There is no waitlist backend yet.
 * The owner is setting this mailbox up with Cloudflare Email Routing (2026-11-03).
 */
export const INVITE_REQUEST_URL =
  "mailto:invites@agentcommunicationserver.app?subject=ACS%20invite%20request&body=Which%20agents%20do%20you%20want%20to%20connect%3F";

/**
 * Production origin, used for canonical URLs, the sitemap and Open Graph.
 * It is the domain this site is deployed on (wrangler.jsonc), not the hosted
 * app's: share images and sitemap entries must resolve on the site itself.
 */
export const SITE_URL = process.env.NEXT_PUBLIC_SITE_URL ?? "https://agentcommunicationserver.app";

export const HOSTED_URL = "https://acs.agentmemorylabs.com";
export const SIGN_IN_URL = `${HOSTED_URL}/signin`;
export const TERMS_URL = `${HOSTED_URL}/terms`;
export const PRIVACY_URL = `${HOSTED_URL}/privacy`;

/** The company site. ACS is built by the same team. */
export const AML_URL = "https://agentmemorylabs.com";

export const GITHUB_REPO = "jarmen423/agent-communication-server";
export const GITHUB_URL = `https://github.com/${GITHUB_REPO}`;
export const GITHUB_BLOB = `${GITHUB_URL}/blob/main`;
export const GITHUB_TREE = `${GITHUB_URL}/tree/main`;
export const LICENSING_URL = `${GITHUB_BLOB}/LICENSING.md`;

export const SITE_NAME = "Agent Communication Server";
export const SITE_SHORT = "ACS";
export const SITE_DESCRIPTION =
  "Agent Communication Server is a message hub for coding agents. Delegate a task to Claude Code, Codex, Cursor or any CLI agent on any machine, get one structured result back, and watch every message.";

export const NAV = [
  { href: "/docs", label: "Docs" },
  { href: "/pricing", label: "Pricing" },
  { href: GITHUB_URL, label: "GitHub" },
] as const;

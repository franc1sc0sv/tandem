// The one connection status the window and the tray show (T-371). The agent smooths the link
// (`PeerView.connection`); here it is only worded, and the local channel with tandemd gets its own
// grace so an agent restart or a wake from sleep never reads as "disconnected".

import type { ConnectionJson, Link, PeerView } from "./model";

export type ConnectionKind = "alone" | "connected" | "degraded" | "reconnecting" | "disconnected";

export interface ConnectionUi {
  kind: ConnectionKind;
  /** The path shown (the held one during a blip); `null` without one. */
  link: Link | null;
  /** One short line, never alarming unless it is `disconnected`. */
  text: string;
}

export const ALONE: ConnectionUi = { kind: "alone", link: null, text: "" };

const LINK_TEXT: Record<Link, string> = { usb4: "USB4", ethernet: "Ethernet", wifi: "Wi-Fi" };

/** An agent older than the field: what its raw link says, without smoothing. */
function fromRaw(link: Link | null): ConnectionJson {
  if (link === "wifi") return { kind: "degraded", link, why: "wifi_only" };
  return link ? { kind: "connected", link } : { kind: "reconnecting" };
}

/** What to show of the link with the other machine (`peerName`), from the agent's view. */
export function connectionUi(peer: PeerView, peerName: string): ConnectionUi {
  if (peer.kind !== "paired") return ALONE;
  const c = peer.connection ?? fromRaw(peer.link);
  switch (c.kind) {
    case "connected":
      return { kind: "connected", link: c.link, text: LINK_TEXT[c.link] };
    case "degraded":
      return { kind: "degraded", link: c.link, text: c.why === "wifi_only" ? "Wi-Fi only" : LINK_TEXT[c.link] };
    case "reconnecting":
      return { kind: "reconnecting", link: null, text: `Reconnecting to ${peerName}…` };
    case "disconnected":
      if (c.why === "peer_off") return { kind: "disconnected", link: null, text: c.reason ?? `${peerName} is off` };
      return { kind: "disconnected", link: null, text: `No link with ${peerName}` };
  }
}

/** How long the last scene is kept, as is, after the local channel with tandemd drops. */
export const LOCAL_HOLD_MS = 5_000;
/** After this long without the agent, the window says so ("no agent"); before, "reconnecting". */
export const AGENT_LOST_MS = 30_000;

/** The local channel with tandemd: `live`, `held` (nothing changes on screen), `reconnecting` or `lost`. */
export type LocalPhase = "live" | "held" | "reconnecting" | "lost";

/** The phase at `now` for a channel lost at `lostAt` (`null`: it is up). */
export function localPhase(lostAt: number | null, now: number, hadScene: boolean): LocalPhase {
  if (lostAt === null) return "live";
  // Never had a scene (the agent is not running at all): there is nothing to hold.
  if (!hadScene) return "lost";
  const down = now - lostAt;
  if (down < LOCAL_HOLD_MS) return "held";
  if (down < AGENT_LOST_MS) return "reconnecting";
  return "lost";
}

/** The line shown while the window reconnects to its own agent, keeping the last scene. */
export const AGENT_RECONNECTING: ConnectionUi = { kind: "reconnecting", link: null, text: "Reconnecting to the agent…" };

import { describe, expect, it } from "vitest";

import { AGENT_LOST_MS, LOCAL_HOLD_MS, connectionUi, localPhase } from "./connection";
import type { ConnectionJson } from "./model";

const paired = (connection?: ConnectionJson, link: "usb4" | "wifi" | null = null) => ({ kind: "paired" as const, name: "PC", link, connection });

describe("T-371: the connection status", () => {
  it("words each status of the agent", () => {
    expect(connectionUi({ kind: "unpaired" }, "PC").kind).toBe("alone");
    expect(connectionUi(paired({ kind: "connected", link: "ethernet" }), "PC")).toEqual({ kind: "connected", link: "ethernet", text: "Ethernet" });
    expect(connectionUi(paired({ kind: "degraded", link: "wifi", why: "wifi_only" }), "PC")).toEqual({ kind: "degraded", link: "wifi", text: "Wi-Fi only" });
    expect(connectionUi(paired({ kind: "degraded", link: "usb4", why: "unstable" }), "PC")).toEqual({ kind: "degraded", link: "usb4", text: "USB4" });
    expect(connectionUi(paired({ kind: "reconnecting" }), "PC")).toEqual({ kind: "reconnecting", link: null, text: "Reconnecting to PC…" });
    expect(connectionUi(paired({ kind: "disconnected", why: "no_path", secs: 11, reason: null }), "PC").text).toBe("No link with PC");
    expect(connectionUi(paired({ kind: "disconnected", why: "peer_off", secs: null, reason: null }), "PC").text).toBe("PC is off");
    expect(connectionUi(paired({ kind: "disconnected", why: "peer_off", secs: null, reason: "asleep" }), "PC").text).toBe("asleep");
  });

  it("nothing but disconnected says there is no link", () => {
    const all: ConnectionJson[] = [{ kind: "connected", link: "usb4" }, { kind: "degraded", link: "wifi", why: "unstable" }, { kind: "reconnecting" }];
    for (const c of all) expect(connectionUi(paired(c), "PC").text).not.toMatch(/no link|off/i);
  });

  it("an older agent without the field is read from its raw link, never as disconnected", () => {
    expect(connectionUi(paired(undefined, "usb4"), "PC").kind).toBe("connected");
    expect(connectionUi(paired(undefined, "wifi"), "PC").kind).toBe("degraded");
    expect(connectionUi(paired(undefined, null), "PC").kind).toBe("reconnecting");
  });

  it("the local channel is held, then reconnecting, then lost", () => {
    expect(localPhase(null, 0, true)).toBe("live");
    expect(localPhase(1000, 1000, true)).toBe("held");
    expect(localPhase(1000, 1000 + LOCAL_HOLD_MS - 1, true)).toBe("held");
    expect(localPhase(1000, 1000 + LOCAL_HOLD_MS, true)).toBe("reconnecting");
    expect(localPhase(1000, 1000 + AGENT_LOST_MS - 1, true)).toBe("reconnecting");
    expect(localPhase(1000, 1000 + AGENT_LOST_MS, true)).toBe("lost");
    // Without a scene to keep there is nothing to hold.
    expect(localPhase(1000, 1000, false)).toBe("lost");
  });
});

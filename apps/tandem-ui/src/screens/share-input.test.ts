// T-380: the switch that shares (or stops sharing) the keyboard and mouse, in the Desk view next to
// the "Input" figure, in the tray and in the Ctrl+K palette; it goes to the agent as `set_prefs`.
import { render, screen } from "@testing-library/svelte";
import userEvent from "@testing-library/user-event";
import { tick } from "svelte";
import { describe, expect, it, vi } from "vitest";

import type { Bridge } from "../lib/bridge";
import { STORE_KEY } from "../lib/context";
import { buildCommands } from "../lib/commands";
import type { Action, Snapshot } from "../lib/model";
import { DemoSource, demoOptions } from "../lib/store/demo";
import { LiveSource } from "../lib/store/live";
import { Store } from "../lib/store/store.svelte";
import Tray from "../Tray.svelte";
import Desk from "./Desk.svelte";

async function demo() {
  const store = new Store(new DemoSource(demoOptions("demo&still")));
  await store.start();
  return store;
}

describe("share keyboard and mouse (demo)", () => {
  it("the Desk view has the switch next to the Input figure and flips the state", async () => {
    const store = await demo();
    render(Desk, { context: new Map([[STORE_KEY, store]]) });
    await tick();
    const sw = screen.getByRole("switch", { name: "Share keyboard and mouse" });
    expect(sw).toHaveAttribute("aria-checked", "true");
    expect(screen.getByText("p99 1.9 ms")).toBeInTheDocument();
    await userEvent.click(sw);
    await tick();
    expect(store.desk.prefs.shareInput).toBe(false);
    expect(screen.getByRole("switch", { name: "Share keyboard and mouse" })).toHaveAttribute("aria-checked", "false");
    expect(screen.getByText("not shared")).toBeInTheDocument();
    await userEvent.click(screen.getByRole("switch", { name: "Share keyboard and mouse" }));
    await tick();
    expect(store.desk.prefs.shareInput).toBe(true);
  });

  it("the tray has the same switch", async () => {
    const store = await demo();
    render(Tray, { store, actions: { showMain: vi.fn(), quit: vi.fn() } });
    await tick();
    await userEvent.click(screen.getByRole("switch", { name: "Share keyboard and mouse" }));
    await tick();
    expect(store.desk.prefs.shareInput).toBe(false);
  });

  it("the palette offers the command that applies to the state", async () => {
    const store = await demo();
    const titles = () => buildCommands(store.desk, store, true).filter((c) => c.id.startsWith("share:")).map((c) => c.title);
    expect(titles()).toEqual(["Stop sharing keyboard and mouse"]);
    await store.setShareInput(false);
    expect(titles()).toEqual(["Share keyboard and mouse"]);
  });
});

function connected(shareInput?: boolean): Snapshot {
  return {
    kind: "connected",
    agent: "b",
    desk: {
      machines: { a: { os: "windows", name: "Workshop", color: "#6cc59a" }, b: null },
      screens: [],
      arrangement: { a_side: "up", align: "end" },
      scenes: [],
      prefs: { cmd_ctrl: true, drag_files: false, ...(shareInput === undefined ? {} : { share_input: shareInput }) },
    },
    state: { on: { a: true, b: true } },
    monitors: [],
    peer: { kind: "paired", name: "Workshop", link: "wifi" },
    pairing: { kind: "idle" },
    input: { server: "b", hub_here: null, session: true, locked: false, missing: [], problem: null, defined: true },
    caps: {
      here: {
        machine: "b",
        name: "Studio",
        os: "windows",
        color: "#d9a75a",
        hub: null,
        input: { capture: true, inject: true, missing: [], process: { exe: "", pid: 1, started: 1 } },
        power: { wake_peer: true, wakeable: true, power_off: true },
        services: [],
      },
      peer: null,
    },
  } as unknown as Snapshot;
}

describe("share keyboard and mouse (against the agent)", () => {
  function live(snap: Snapshot) {
    const act = vi.fn(async (_a: Action) => ({ kind: "done" as const }));
    const bridge = { snapshot: async () => snap, onSnapshot: async () => {}, act, shortcuts: async () => ({ items: [], mac: false }) } as unknown as Bridge;
    return { source: new LiveSource(bridge), act };
  }

  it("a desk without the field reads as shared and the switch sends the whole pair", async () => {
    const { source, act } = live(connected());
    const store = new Store(source);
    await store.start();
    expect(store.desk.prefs.shareInput).toBe(true);
    await store.setShareInput(false);
    expect(act).toHaveBeenCalledWith({ kind: "set_prefs", cmd_ctrl: true, drag_files: false, share_input: false });
  });

  it("an agent that says it is off shows it off", async () => {
    const { source } = live(connected(false));
    const store = new Store(source);
    await store.start();
    expect(store.desk.prefs.shareInput).toBe(false);
  });
});

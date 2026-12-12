// The real source: the state of tandemd over the IPC (through Tauri). Translates the
// agent's `Snapshot` into the screens' `DeskView`.
//
// Today the IPC sends a full snapshot with every change: `watch` only remembers which topics the
// visible screen asks for. Per-topic events (resources, tunnels, modules) arrive with
// T-098/T-102/T-104 and are subscribed to here.

import { ASSUMED_PPI, DEFAULT_ARRANGEMENT, EMPTY_LAYOUT, isVertical, placePhysical, ratioLabel, type Arrangement, type LayoutScreen, type LayoutView } from "../arrangement";
import type { Bridge } from "../bridge";
import type { CrossSample } from "../crossing";
import { nextLive, summaryOf } from "../machine";
import { machineColor, machineName, other } from "../machines";
import type { Action, ActionResult, AdminView, Bindings, BuiltinMode, Caps, Desk, DragStatus, Link, Machine, MachineCaps, MonitorInput, Side, Permission, ResourceSample, SceneJson, ScreenRefJson, SetupView, ShortcutsView, Snapshot, TxnView } from "../model";
import { devicesOfHub } from "../wizard";
import { gbpsOf, linkSummary, measuredText, networkFromWire, primaryOf } from "../network";
import { deskScreens, monitorsUi, shortMonitor, standOf } from "../monitors";
import { sceneView } from "../scenes";
import { grantTo, permissionState } from "../permissions";
import type { ActResult, Capability, CursorEvent, DeskChange, DeskView, FilesView, EnvView, HardwareView, LinkKind, LiveChunk, LiveView, MachineView, ModuleView, NetworkView, OutputChunk, OutputCursor, PairActionKind, PermissionsView, PrefsView, ProcessRow, Source, Topic, TransferView, TunnelView } from "./types";
import { addTransfer, liveChunk, newMemory, outputChunk, processRow, tunnelsFromWire, type LiveOutputWire, type Memory, type ProjectWire } from "../tunnels";
import type { UpdateView } from "../updates";
import { EMPTY_NETWORK } from "./types";
import { AGENT_RECONNECTING, ALONE, LOCAL_HOLD_MS, AGENT_LOST_MS, connectionUi, localPhase } from "../connection";

/** The live resources of each side, built from the agent's samples. */
export type LiveByMachine = Partial<Record<Machine, LiveView | null>>;

/** How long to wait for the first cursor sample after a crossing before reporting it without a position. */
const CROSS_SETTLE_MS = 250;

const MAC_PERMISSIONS: Permission[] = ["accessibility", "input_monitoring", "local_network"];

const OS_NAME = { macos: "macOS", windows: "Windows" } as const;

/** The desk name when it has none of its own. */
export const DEFAULT_DESK_NAME = "My desk";

export const EMPTY_DESK: DeskView = {
  ready: false,
  lockShortcut: ["ScrollLock"],
  locked: false,
  deskName: DEFAULT_DESK_NAME,
  trouble: "none",
  troubleText: "",
  connection: ALONE,
  here: "a",
  machines: { a: null, b: null },
  link: { kind: null, gbps: null, ms: null, inputP99: null },
  network: EMPTY_NETWORK,
  tunnels: [],
  scenes: [],
  activeScene: null,
  monitors: [],
  pair: { peer: { kind: "unpaired" }, pairing: { kind: "idle" } },
  permissions: { needed: false, rows: [], binary: null },
  layout: EMPTY_LAYOUT,
  prefs: { cmdCtrl: true, dragFiles: true, shareInput: true, clipboard: true },
};

/** The agent's snapshot does not have the shape this UI version expects. */
export class ShapeError extends Error {
  constructor(what: string) {
    super(`the agent replied with something this version of the app does not understand (${what})`);
    this.name = "ShapeError";
  }
}

const isSide = (m: unknown): m is Machine => m === "a" || m === "b";
const isObj = (v: unknown): v is Record<string, unknown> => typeof v === "object" && v !== null;

/**
 * Checks what the UI reads from a connected snapshot. An agent of another version (for example
 * one with `mac`/`pc` sides) gives a trouble state with the reason, not a hung window.
 */
export function checkSnapshot(snap: unknown): asserts snap is Snapshot {
  if (!isObj(snap) || typeof snap.kind !== "string") throw new ShapeError("no “kind”");
  if (snap.kind !== "connected") return;
  if (!isSide(snap.agent)) throw new ShapeError(`side “${String(snap.agent)}”`);
  const desk = snap.desk;
  if (!isObj(desk) || !isObj(desk.machines) || !Array.isArray(desk.screens) || (desk.arrangement !== null && !isObj(desk.arrangement))) throw new ShapeError("desk");
  if (!isObj(snap.state) || !isObj(snap.state.on) || typeof snap.state.on.a !== "boolean" || typeof snap.state.on.b !== "boolean") throw new ShapeError("on");
  if (!isObj(snap.peer) || !isObj(snap.pairing)) throw new ShapeError("pairing");
  if (!Array.isArray(desk.scenes)) throw new ShapeError("scenes");
  if (!Array.isArray(snap.monitors)) throw new ShapeError("monitors");
  if (!isObj(snap.input) || !Array.isArray(snap.input.missing)) throw new ShapeError("input");
  const caps = snap.caps;
  if (!isObj(caps) || !isObj(caps.here) || !isSide(caps.here.machine) || !isObj(caps.here.input)) throw new ShapeError("capabilities");
  if (caps.peer !== null && (!isObj(caps.peer) || !isSide(caps.peer.machine))) throw new ShapeError("the other one’s capabilities");
}

/** Keyboard and mouse according to the desk; what the agent does not say counts as "on" (as in its `Default`). */
export function prefsOf(desk: Desk, scene: string | null = null): PrefsView {
  const on = (m: Machine) => desk.modules?.[m]?.clipboard !== false;
  const active = scene === null ? undefined : desk.scenes?.find((s) => s.id === scene);
  const share = active?.input_sharing && active.input_sharing !== "desk" ? { sceneShare: active.input_sharing, sceneName: active.name } : {};
  return { ...share, cmdCtrl: desk.prefs?.cmd_ctrl ?? true, dragFiles: desk.prefs?.drag_files ?? true, shareInput: desk.prefs?.share_input ?? true, clipboard: on("a") && on("b") };
}

function permissionsOf(here: MachineCaps): PermissionsView {
  if (here.os !== "macos") return { needed: false, rows: [], binary: null };
  return { needed: true, rows: MAC_PERMISSIONS.map((id) => ({ id, state: permissionState(here, id) })), binary: grantTo(here) };
}

function modulesOf(c: MachineCaps | null): ModuleView[] {
  // If it is not available, the line says why (T-098: actionable reasons).
  return (c?.modules ?? []).map((m) => ({ id: m.id, name: m.name, state: m.state, detail: m.state === "unavailable" && m.reason ? m.reason : m.detail, switchable: m.switchable }));
}

function hardwareOf(c: MachineCaps | null): HardwareView | null {
  const h = c?.hardware;
  if (!h) return null;
  const g = h.gpus[0];
  return { cpu: h.cpu, cores: h.cores, memory: h.memory, gpu: g ? { name: g.name, vram: g.vram } : null };
}

function environmentsOf(c: MachineCaps | null): EnvView[] {
  return (c?.environments ?? []).map((e) => ({ id: e.id, kind: e.kind, name: e.name, default: e.default, ready: e.ready, detail: e.detail }));
}

function machineView(who: Machine, here: Machine, caps: Caps, snap: Extract<Snapshot, { kind: "connected" }>, live: LiveView | null): MachineView | null {
  const c: MachineCaps | null = caps.here.machine === who ? caps.here : caps.peer?.machine === who ? caps.peer : null;
  const info = snap.desk.machines?.[who] ?? null;
  if (!c && !info) return null;
  const os = c?.os ?? info?.os ?? "windows";
  const on = snap.state.on[who];
  const power = who === here || on ? "on" : "off";
  const shown = power === "on" ? live : null;
  return {
    id: who,
    name: machineName(who, caps, snap.desk),
    os,
    color: machineColor(who, caps, snap.desk),
    detail: OS_NAME[os] ?? os,
    here: who === here,
    power,
    resources: shown ? summaryOf(shown) : null,
    modules: modulesOf(c),
    system: OS_NAME[os] ?? os,
    hardware: hardwareOf(c),
    environments: environmentsOf(c),
    inputDevices: devicesOfHub(c?.hub),
    live: shown,
    wake: who === here ? null : { mac: caps.here.power.wol_mac ?? null },
    ...(os === "macos" ? { builtinDisplay: snap.desk.builtin_display?.[who] ?? "external-only" } : {}),
  };
}

const LINK_KIND: Record<Link, DeskView["link"]["kind"]> = { usb4: "usb4", ethernet: "ethernet", wifi: "wifi" };

/** The summary of the path carrying the input, from the network the agent pushes while the link is shown. */
function linkOf(kind: DeskView["link"]["kind"], network: NetworkView): DeskView["link"] {
  return linkSummary(kind, network);
}

/** The desk the UI draws from the agent's snapshot. Pure; throws `ShapeError`. */
export function deskFromSnapshot(raw: Snapshot, live: LiveByMachine = {}, network: NetworkView = EMPTY_NETWORK, tunnels: TunnelView[] = []): DeskView {
  const snap: unknown = raw;
  checkSnapshot(snap);
  if (snap.kind === "connecting") return EMPTY_DESK;
  if (snap.kind === "unavailable") {
    return { ...EMPTY_DESK, ready: true, trouble: "no-agent", troubleText: snap.reason };
  }
  const here = snap.agent;
  const peer = other(here);
  const machines = { a: machineView("a", here, snap.caps, snap, live.a ?? null), b: machineView("b", here, snap.caps, snap, live.b ?? null) };
  const peerName = machineName(peer, snap.caps, snap.desk);
  // What the window says of the link is the agent's smoothed status, never the raw link (T-371).
  const connection = connectionUi(snap.peer, peerName);
  let trouble: DeskView["trouble"] = "none";
  let troubleText = "";
  if (snap.input.missing.length > 0) {
    trouble = "permissions";
    troubleText = "Permissions are missing on this machine";
  } else if (snap.peer.kind === "paired" && !snap.state.on[peer]) {
    trouble = "peer-off";
    troubleText = `${peerName} is off`;
  } else if (snap.peer.kind === "paired" && connection.kind === "disconnected") {
    trouble = "link-down";
    troubleText = connection.text;
  }
  const monitors = monitorsUi(snap.monitors);
  // Shortcuts are written according to this machine's system, not the browser's.
  const mac = snap.caps.here.os === "macos";
  const name = (m: Machine) => machineName(m, snap.caps, snap.desk);
  return {
    ...EMPTY_DESK,
    ready: true,
    deskName: snap.desk.desk_name?.trim() || DEFAULT_DESK_NAME,
    monitors,
    scenes: snap.desk.scenes.map((sc) => sceneView(sc, { monitors, name, mac })),
    activeScene: snap.state.scene ?? null,
    prefs: prefsOf(snap.desk, snap.state.scene ?? null),
    lockShortcut: snap.desk.shortcuts?.lock ?? ["ScrollLock"],
    locked: snap.input.locked === true,
    trouble,
    troubleText,
    connection,
    here,
    machines,
    link: linkOf(connection.link ? LINK_KIND[connection.link] : null, network),
    network,
    tunnels,
    pair: { peer: snap.peer, pairing: snap.pairing },
    permissions: permissionsOf(snap.caps.here),
    layout: layoutFromDesk(snap),
  };
}

/** The id the agent gives a machine's own panel (`tandemd`'s `screens::BUILTIN_ID`, T-378). */
export const BUILTIN_SCREEN = "builtin";

function panelName(mac: boolean): string {
  return mac ? "MacBook" : "Laptop";
}

/**
 * The arrangement screens according to the desk: those declared by each machine, or one per
 * machine if it declared none. A screen that is a monitor of the desk's `[[cables]]` (the end of
 * that machine names it) takes the monitor's name and its physical size from the EDID (T-356);
 * any other is estimated with [`ASSUMED_PPI`] from its logical points.
 */
export function layoutFromDesk(snap: Extract<Snapshot, { kind: "connected" }>): LayoutView {
  const screens: LayoutScreen[] = [];
  const monitors = monitorsUi(snap.monitors);
  // A monitor that shows the other machine is not a screen of this one (T-340): drawn once. One
  // that shows neither (off, standby, unplugged input) is drawn once, dimmed (T-349).
  const { hidden, dim } = deskScreens(snap.desk.cables, monitors, (m) => machineName(m, snap.caps, snap.desk));
  const monitorOn = (m: Machine, screen: string) => {
    const c = (snap.desk.cables ?? []).find((x) => x[m]?.screen === screen);
    return c ? (monitors.find((x) => x.id === c.monitor) ?? null) : null;
  };
  for (const m of ["a", "b"] as Machine[]) {
    const name = machineName(m, snap.caps, snap.desk);
    const known = snap.desk.machines?.[m] ?? (snap.caps.here.machine === m ? snap.caps.here : snap.caps.peer?.machine === m ? snap.caps.peer : null);
    if (!known) continue;
    const mac = known.os === "macos";
    const declared = snap.desk.screens.filter((s) => s.machine === m);
    // Without `[[screens]]` (the normal case after pairing) the ones the engine of each system reads are used.
    const engine = (snap.agent === m ? snap.input.screens : snap.input.peer_screens) ?? [];
    const all = declared.length > 0 ? declared : engine.map((s) => ({ id: s.id, x: s.x, y: s.y, width: s.width, height: s.height, scale: s.scale_milli / 1000 }));
    const own = all.filter((s) => !hidden[m].includes(s.id));
    // Every screen it has shows the other machine: nothing of it to draw.
    if (all.length > 0 && own.length === 0) continue;
    if (own.length === 0) {
      screens.push({ id: `desk-${m}`, machine: m, name, short: name.split(" ")[0] ?? name, ask: name, x: 0, y: 0, w: 16, h: 10, size: "—", res: "—", ratio: "—", scale: "—", usable: true, line: name });
      continue;
    }
    const parts = own.map((s) => {
      const mon = monitorOn(m, s.id);
      // macOS gives points; Windows, physical pixels that the scale converts to logical ones.
      const logical = mac ? 1 : s.scale || 1;
      const size = mon?.sizeMm;
      return {
        s,
        mon,
        part: { x: s.x, y: s.y, w: s.width, h: s.height, pw: size ? size[0] / 25.4 : s.width / logical / ASSUMED_PPI, ph: size ? size[1] / 25.4 : s.height / logical / ASSUMED_PPI },
      };
    });
    const at = placePhysical(parts.map((p) => p.part));
    parts.forEach(({ s, mon, part }, i) => {
      // The machine's own panel (T-378): not a monitor of the desk, a laptop screen of that machine.
      const panel = !mon && s.id === BUILTIN_SCREEN;
      const short = mon ? shortMonitor(mon.name, mon.sizeMm) : panel ? panelName(mac) : s.id;
      const sized = mon?.sizeMm !== undefined;
      screens.push({
        id: `${m}:${s.id}`,
        machine: m,
        name: mon?.name ?? (panel ? `${panelName(mac)} · ${name}` : s.id),
        short,
        ask: mon || panel ? `the ${short}` : s.id,
        x: at[i]?.x ?? 0,
        y: at[i]?.y ?? 0,
        w: part.pw,
        h: part.ph,
        size: sized ? short : "—",
        res: `${s.width} × ${s.height}`,
        ratio: ratioLabel(s.width, s.height),
        scale: `${Math.round(s.scale * 100)} %`,
        usable: true,
        line: name,
        native: { id: s.id, x: s.x, y: s.y, w: s.width, h: s.height },
        ...(mon ? { external: true, stand: standOf(mon.name, mon.sizeMm) } : panel ? { external: false } : {}),
        ...(dim[m][s.id] !== undefined ? { dim: dim[m][s.id] } : {}),
      });
    });
  }
  const arr = snap.desk.arrangement;
  const order = (arr?.order ?? []).map((r) => `${r.machine}:${r.id}`);
  const arrangement: Arrangement = arr ? { aSide: arr.a_side, align: arr.align, ...(order.length > 0 ? { order } : {}) } : DEFAULT_ARRANGEMENT;
  return { screens, arrangement };
}

/** The custom order as the desk stores it: `a:<id>` → `{ machine: "a", id }` (T-369). */
export function orderJson(order: string[] | undefined): ScreenRefJson[] {
  return (order ?? []).flatMap((u) => {
    const machine = u.startsWith("a:") ? "a" : u.startsWith("b:") ? "b" : null;
    return machine ? [{ machine, id: u.slice(2) }] : [];
  });
}

/** The trouble state of an error when talking to the agent. */
export function deskFromError(e: unknown): DeskView {
  return { ...EMPTY_DESK, ready: true, trouble: "no-agent", troubleText: e instanceof Error ? e.message : String(e) };
}

function result(r: ActionResult): ActResult {
  if (r.kind === "rejected" || r.kind === "unavailable") return { ok: false, reason: r.reason };
  return r.kind === "accepted" ? { ok: true, txn: r.txn } : { ok: true };
}

export class LiveSource implements Source {
  private topics: Topic[] = [];
  private last: Snapshot = { kind: "connecting" };
  private live: LiveByMachine = {};
  /** Live resources were requested from the agent. */
  private watching = false;
  private network: NetworkView = EMPTY_NETWORK;
  /** The live network was requested from the agent. */
  private watchingNetwork = false;
  /** The tunnels as the agent last sent them, and what the window remembers about them. */
  private groups: ProjectWire[] = [];
  private readonly memory: Memory = newMemory();
  private tunnels: TunnelView[] = [];
  /** Tunnels have arrived (by event or by request): a late request does not overwrite the newer one. */
  private gotTunnels = false;
  private askedTunnels = false;
  /** Who receives the live cursor; the agent only sends it while someone is listening. */
  private readonly cursorListeners = new Set<(e: CursorEvent) => void>();

  constructor(private readonly bridge: Bridge) {}

  async start(onDesk: (d: DeskView) => void, onChange?: (c: DeskChange) => void, onTransfer?: (t: TransferView) => void): Promise<void> {
    // An error reading a snapshot does not hang the window: it is shown as "no agent" with the reason.
    // The local channel with tandemd (T-371): when it drops, the last scene stays as is for
    // `LOCAL_HOLD_MS`, then says "reconnecting to the agent" until `AGENT_LOST_MS`; only then "no agent".
    let lostAt: number | null = null;
    let shown: DeskView | null = null;
    let recheck: ReturnType<typeof setTimeout> | null = null;
    const held = (s: Snapshot): boolean => {
      if (s.kind !== "unavailable" || shown === null) return false;
      const now = Date.now();
      lostAt ??= now;
      const phase = localPhase(lostAt, now, true);
      if (phase === "lost") return false;
      if (phase === "reconnecting") onDesk({ ...shown, connection: AGENT_RECONNECTING });
      if (recheck !== null) clearTimeout(recheck);
      const at = lostAt + (phase === "held" ? LOCAL_HOLD_MS : AGENT_LOST_MS);
      recheck = setTimeout(() => {
        recheck = null;
        if (this.last.kind !== "connected" || lostAt === null) return;
        push(s);
      }, Math.max(0, at - now));
      return true;
    };
    const push = (s: Snapshot) => {
      try {
        if (held(s)) return;
        const d = deskFromSnapshot(s, this.live, s.kind === "connected" ? this.network : EMPTY_NETWORK, s.kind === "connected" ? this.tunnels : []);
        this.last = s;
        onDesk(d);
        if (s.kind === "connected") {
          lostAt = null;
          shown = d;
          if (recheck !== null) clearTimeout(recheck);
          recheck = null;
          askTunnels();
        } else {
          shown = null;
        }
      } catch (e) {
        this.last = { kind: "connecting" };
        shown = null;
        onDesk(deskFromError(e));
      }
    };
    // The session only pushes the tunnels on connect and on each change: a window that opens
    // or reloads later requests them once (T-154). Any other response is ignored.
    const retunnel = () => {
      this.tunnels = tunnelsFromWire(this.groups, Date.now(), this.memory);
      if (this.last.kind === "connected" && lostAt === null) push(this.last);
    };
    const askTunnels = () => {
      if (this.askedTunnels || typeof this.bridge.act !== "function") return;
      this.askedTunnels = true;
      Promise.resolve(this.bridge.act({ kind: "tunnels" }))
        .then((r) => {
          if (r?.kind !== "tunnels" || this.gotTunnels) return;
          this.gotTunnels = true;
          this.groups = r.tunnels;
          retunnel();
        })
        .catch(() => {
          this.askedTunnels = false;
        });
    };
    await this.bridge.onSnapshot(push);
    // The "Changed from X · Undo" notice (D5): it only travels through the notices, not through the snapshot.
    void Promise.resolve(
      this.bridge.onNotice?.((n) => {
        if (n.kind === "desk_changed") onChange?.({ by: n.by, rev: n.rev, summary: n.summary, undoTo: n.undo_to });
        else if (n.kind === "transfer") onTransfer?.({ upload: n.upload, path: n.path, done: n.done, total: n.total, finished: n.finished });
      }),
    ).catch(() => {});
    // The samples arrive separately (one per second): each advances its machine's line.
    // The subscription is not awaited: the snapshot must not depend on that channel responding.
    void Promise.resolve(
      this.bridge.onResources?.((machine: Machine, r: ResourceSample) => {
        this.live = { ...this.live, [machine]: nextLive(this.live[machine] ?? null, r) };
        if (this.last.kind === "connected" && lostAt === null) push(this.last);
      }),
    ).catch(() => {});
    // The same with the network: each state is painted with the latest snapshot.
    void Promise.resolve(
      this.bridge.onNetwork?.((w) => {
        this.network = networkFromWire(w, Date.now());
        if (this.last.kind === "connected" && lostAt === null) push(this.last);
      }),
    ).catch(() => {});
    // The tunnels arrive on connect and on each change, without asking for them; the progress of the copies
    // feeds each one's traffic.
    void Promise.resolve(
      this.bridge.onTunnels?.((g) => {
        this.gotTunnels = true;
        this.groups = g;
        retunnel();
      }),
    ).catch(() => {});
    void Promise.resolve(
      this.bridge.onTransfer?.((t) => {
        addTransfer(this.memory, t);
        retunnel();
      }),
    ).catch(() => {});
    this.bindNotices().catch(() => {});
    // Back from sleep or from the background the session reconnects and asks for everything
    // again (the fresh scene arrives as a snapshot); the cached one is shown meanwhile.
    if (typeof document !== "undefined") {
      document.addEventListener("visibilitychange", () => {
        if (document.visibilityState !== "visible") return;
        this.refresh();
      });
    }
    push(await this.bridge.snapshot());
  }

  /** Asks the session to reconnect and send everything again (T-371); the new scene arrives as a snapshot. */
  refresh(): void {
    if (typeof this.bridge.refresh === "function") Promise.resolve(this.bridge.refresh()).catch(() => {});
  }

  /** Resources and the network are requested only while a visible screen shows them. */
  watch(topics: Topic[]): void {
    this.topics = [...topics];
    if (typeof this.bridge.act !== "function") return;
    const resources = topics.includes("resources");
    if (resources !== this.watching) {
      this.watching = resources;
      // The session remembers the request and repeats it on reconnect; if it fails now, there is no agent.
      this.bridge.act({ kind: "watch_resources", on: resources }).catch(() => {});
    }
    // The link summary (Desk, tray) is the network's numbers too (T-356).
    const network = topics.includes("network") || topics.includes("link");
    if (network !== this.watchingNetwork) {
      this.watchingNetwork = network;
      this.bridge.act({ kind: "watch_network", on: network }).catch(() => {});
    }
  }

  private async ask(action: Action): Promise<ActResult> {
    return result(await this.bridge.act(action));
  }

  get currentTopics(): Topic[] {
    return this.topics;
  }

  async applyScene(id: string): Promise<ActResult> {
    return result(await this.bridge.act({ kind: "apply_scene", id }));
  }

  async switchMonitor(monitor: string, input: MonitorInput): Promise<ActResult> {
    return result(await this.bridge.act({ kind: "switch_monitor", monitor, input }));
  }

  async monitorPower(monitor: string, on: boolean): Promise<ActResult> {
    return result(await this.bridge.act({ kind: "monitor_power", monitor, on }));
  }

  async saveScene(scene: SceneJson, isNew: boolean): Promise<ActResult> {
    const r = result(await this.bridge.act(isNew ? { kind: "add_scene", scene } : { kind: "edit_scene", scene }));
    return r.ok ? { ok: true, text: `Scene “${scene.name}” saved` } : r;
  }

  /** No command in the agent's IPC: `can("forget")` is false and the screen does not offer the action. */
  async forgetMonitor(): Promise<ActResult> {
    return { ok: false, reason: "The agent cannot forget a monitor yet" };
  }

  private probeListeners = new Set<(m: Machine) => void>();

  private txnListeners = new Set<(e: TxnView, at?: number, origin?: { title: string; doneText: string }) => void>();
  private dragListeners = new Set<(s: DragStatus) => void>();
  /** The Tauri event cannot be unsubscribed: it is listened to once and distributed (transactions, cursor and drag). */
  private noticesBound: Promise<void> | null = null;

  private bindNotices(): Promise<void> {
    this.noticesBound ??= Promise.resolve(
      this.bridge.onNotice?.((n) => {
        if (n.kind === "txn") for (const l of this.txnListeners) l(n.event);
        else if (n.kind === "key_probe") {
          for (const m of [n.event.heard, n.event.second]) {
            if (m) for (const f of [...this.probeListeners]) f(m);
          }
        } else if (n.kind === "cursor" || n.kind === "crossed") for (const f of [...this.cursorListeners]) f(n);
        else if (n.kind === "drag") for (const l of this.dragListeners) l(n.status);
      }),
    );
    return this.noticesBound;
  }

  async watchTxn(onEvent: (e: TxnView, at?: number, origin?: { title: string; doneText: string }) => void): Promise<() => void> {
    await this.bindNotices();
    this.txnListeners.add(onEvent);
    return () => {
      this.txnListeners.delete(onEvent);
    };
  }

  async watchDrag(onStatus: (s: DragStatus) => void): Promise<() => void> {
    await this.bindNotices();
    this.dragListeners.add(onStatus);
    return () => {
      this.dragListeners.delete(onStatus);
    };
  }

  async refreshConnection(): Promise<ActResult> {
    const r = await this.bridge.act({ kind: "refresh_connection" });
    if (r.kind === "accepted" || r.kind === "done") return { ok: true, text: "Refreshing the connection…" };
    return { ok: false, reason: "reason" in r ? r.reason : "The agent did not accept it" };
  }

  /** 3 s bandwidth test over `path` (by default, the path carrying the input). */
  async measureLink(path?: LinkKind): Promise<ActResult> {
    const peerLink = this.last.kind === "connected" && this.last.peer.kind === "paired" ? this.last.peer.link : null;
    const kind = path ?? primaryOf(this.network)?.kind ?? peerLink;
    if (!kind) return { ok: false, reason: "No link with the other machine" };
    const r = await this.bridge.act({ kind: "measure_link", path: kind });
    if (r.kind === "bandwidth") return { ok: true, text: measuredText(kind, gbpsOf(r.bytes_per_sec) ?? 0) };
    return { ok: false, reason: "reason" in r ? r.reason : "No answer from the other machine" };
  }

  setModule(machine: Machine, module: string, on: boolean): Promise<ActResult> {
    return this.ask({ kind: "set_module", machine, module, on });
  }

  rescan(machine: Machine): Promise<ActResult> {
    return this.ask({ kind: "rescan", machine });
  }

  setPrefs(p: { cmdCtrl: boolean; dragFiles: boolean; shareInput: boolean }): Promise<ActResult> {
    return this.ask({ kind: "set_prefs", cmd_ctrl: p.cmdCtrl, drag_files: p.dragFiles, share_input: p.shareInput });
  }

  setBuiltinDisplay(machine: Machine, mode: BuiltinMode): Promise<ActResult> {
    return this.ask({ kind: "set_builtin_display", machine, mode });
  }

  setDeskName(name: string): Promise<ActResult> {
    return this.ask({ kind: "set_desk_name", name });
  }

  setWol(mac: string | null): Promise<ActResult> {
    return this.ask({ kind: "set_wol", mac });
  }

  setLockShortcut(lock: string[]): Promise<ActResult> {
    return this.ask({ kind: "set_lock_shortcut", lock });
  }

  async undoDesk(rev: number): Promise<ActResult> {
    const r = await this.ask({ kind: "undo_desk", to_rev: rev });
    return r.ok ? { ok: true, text: "Change undone" } : r;
  }

  async files(): Promise<FilesView> {
    return this.bridge.files();
  }

  async openFiles(target: "config" | "logs"): Promise<ActResult> {
    try {
      await this.bridge.openFiles(target);
      return { ok: true };
    } catch (e) {
      return { ok: false, reason: e instanceof Error ? e.message : String(e) };
    }
  }

  editMachine(machine: Machine, edit: { name?: string; color?: string }): Promise<ActResult> {
    return this.ask({ kind: "set_machine", machine, ...edit });
  }

  async setArrangement(a: Arrangement): Promise<ActResult> {
    const r = result(await this.bridge.act({ kind: "set_arrangement", a_side: a.aSide, align: a.align, order: orderJson(a.order) }));
    return r.ok ? { ok: true, text: "Arrangement saved" } : r;
  }

  async watchCursor(onEvent: (e: CursorEvent) => void): Promise<() => void> {
    if (typeof this.bridge.onNotice !== "function") throw new Error("The agent does not report the cursor yet");
    this.cursorListeners.add(onEvent);
    if (this.cursorListeners.size === 1) {
      const r = await this.bridge.act({ kind: "watch_cursor", on: true });
      if (r.kind === "rejected" || r.kind === "unavailable") {
        this.cursorListeners.delete(onEvent);
        throw new Error(r.reason);
      }
    }
    return () => {
      if (!this.cursorListeners.delete(onEvent) || this.cursorListeners.size > 0) return;
      this.bridge.act({ kind: "watch_cursor", on: false }).catch(() => {});
    };
  }

  async watchKeyProbe(onHeard: (m: Machine) => void): Promise<() => void> {
    await this.bindNotices();
    this.probeListeners.add(onHeard);
    if (this.probeListeners.size === 1) {
      const r = await this.bridge.act({ kind: "key_probe", on: true });
      if (r.kind === "rejected" || r.kind === "unavailable") {
        this.probeListeners.delete(onHeard);
        throw new Error(r.reason);
      }
    }
    return () => {
      if (!this.probeListeners.delete(onHeard) || this.probeListeners.size > 0) return;
      this.bridge.act({ kind: "key_probe", on: false }).catch(() => {});
    };
  }

  /**
   * The crossing test with what the engine reports (T-128): each `Crossed` is a real crossing. The
   * entry point comes from the first cursor sample already on the other machine; if it does not arrive
   * within [`CROSS_SETTLE_MS`], the crossing is reported without a position (`of: 0`) instead of inventing one.
   */
  async watchCrossing(onCross: (s: CrossSample) => void): Promise<() => void> {
    let pending: { from: Machine; to: Machine; edge: Side; t0: number; timer: ReturnType<typeof setTimeout> } | null = null;
    const emit = (p: NonNullable<typeof pending>, at: number, of: number, ms: number | null) => {
      clearTimeout(p.timer);
      if (pending === p) pending = null;
      onCross({ from: p.from, to: p.to, edge: p.edge, at, of, ms });
    };
    const stop = await this.watchCursor((e) => {
      if (e.kind === "crossed") {
        const t0 = performance.now();
        const p = { from: e.from, to: e.to, edge: e.edge, t0, timer: setTimeout(() => emit(p, 0, 0, null), CROSS_SETTLE_MS) };
        if (pending) clearTimeout(pending.timer);
        pending = p;
      } else if (pending && e.sample.machine === pending.to) {
        const p = pending;
        const layout = this.last.kind === "connected" ? layoutFromDesk(this.last) : EMPTY_LAYOUT;
        const mine = layout.screens.filter((s) => s.machine === p.to);
        const on = mine.find((s) => s.native?.id === e.sample.screen) ?? mine[0];
        const vertical = isVertical(p.edge);
        const len = vertical ? on?.native?.h : on?.native?.w;
        const start = vertical ? on?.native?.y : on?.native?.x;
        const at = (vertical ? e.sample.y : e.sample.x) - (start ?? 0);
        emit(p, len ? Math.round(at) : 0, len ?? 0, performance.now() - p.t0);
      }
    });
    return () => {
      if (pending) clearTimeout(pending.timer);
      pending = null;
      stop();
    };
  }

  async reportHeardKey(): Promise<void> {
    await this.bridge.act({ kind: "heard_key" });
  }

  async pairAction(kind: PairActionKind): Promise<ActResult> {
    return result(await this.bridge.act({ kind }));
  }

  async lockHere(on: boolean): Promise<ActResult> {
    const r = result(await this.bridge.act({ kind: "lock_here", on }));
    return r.ok ? { ok: true, text: on ? "Cursor locked here" : "Lock removed" } : r;
  }

  async requestPermissions(): Promise<ActResult> {
    return result(await this.bridge.act({ kind: "request_permissions" }));
  }

  async checkLocalNetwork(): Promise<ActResult> {
    const r = result(await this.bridge.act({ kind: "check_local_network" }));
    return r.ok ? { ok: true, text: "Tandem tried the local network again: if macOS asks, choose Allow" } : r;
  }

  async openPermission(p: Permission): Promise<ActResult> {
    await this.bridge.openSettings(p);
    return { ok: true };
  }

  async restartAgent(): Promise<ActResult> {
    await this.bridge.restartAgent();
    return { ok: true, text: "tandemd is restarting: permissions are re-checked in a few seconds" };
  }

  adminStatus(): Promise<AdminView> {
    return this.bridge.adminStatus();
  }

  installAdmin(): Promise<AdminView> {
    return this.bridge.installAdmin();
  }

  setup(): Promise<SetupView> {
    return this.bridge.setup();
  }

  async finishSetup(): Promise<void> {
    await this.bridge.finishSetup();
  }

  shortcuts(): Promise<ShortcutsView> {
    return this.bridge.shortcuts();
  }

  setShortcuts(b: Bindings): Promise<ShortcutsView> {
    return this.bridge.setShortcuts(b);
  }

  hideMain(): Promise<void> {
    return this.bridge.hideMain();
  }

  private updateListener: ((v: UpdateView) => void) | null = null;

  async updates(onChange: (v: UpdateView) => void): Promise<UpdateView> {
    // A single listener for the event: the tab can be opened and closed many times.
    if (this.updateListener === null) await this.bridge.onUpdates((v) => this.updateListener?.(v));
    this.updateListener = onChange;
    return this.bridge.updates();
  }

  checkUpdates(): Promise<UpdateView> {
    return this.bridge.checkUpdates();
  }

  updateAll(): Promise<UpdateView> {
    return this.bridge.updateAll();
  }

  setAutoUpdate(on: boolean): Promise<UpdateView> {
    return this.bridge.setAutoUpdate(on);
  }

  async processes(tunnel: string): Promise<ProcessRow[]> {
    const r = await this.bridge.act({ kind: "processes", tunnel });
    if (r.kind === "processes") return r.processes.map(processRow);
    throw new Error(r.kind === "rejected" || r.kind === "unavailable" ? r.reason : "the agent did not answer with processes");
  }

  /** Only a core that forwards the output event can push it. */
  get pushesOutput(): boolean {
    return this.bridge.onOutput !== undefined;
  }

  /** The single listener of the output event, and who receives it now (one watch per window). */
  private outputBound: Promise<void> | null = null;
  private outputListener: ((o: LiveOutputWire) => void) | null = null;

  async watchOutput(tunnel: string, process: number, from: OutputCursor, onChunk: (c: LiveChunk) => void): Promise<() => void> {
    this.outputBound ??= Promise.resolve(this.bridge.onOutput?.((o) => this.outputListener?.(o)));
    await this.outputBound;
    const mine = (o: LiveOutputWire) => {
      if (o.tunnel === tunnel && o.process.id === process) onChunk(liveChunk(o));
    };
    this.outputListener = mine;
    const r = await this.bridge.act({ kind: "watch_output", tunnel, process, stdout: from.stdout, stderr: from.stderr });
    if (r.kind !== "done") {
      if (this.outputListener === mine) this.outputListener = null;
      throw new Error(r.kind === "rejected" || r.kind === "unavailable" ? r.reason : "the agent did not accept the watch");
    }
    return () => {
      // Another view may have taken over in the meantime: only the current one stops it.
      if (this.outputListener !== mine) return;
      this.outputListener = null;
      void Promise.resolve(this.bridge.act({ kind: "stop_output" })).catch(() => {});
    };
  }

  async output(tunnel: string, process: number, from: OutputCursor): Promise<OutputChunk> {
    const r = await this.bridge.act({ kind: "output", tunnel, process, stdout: from.stdout, stderr: from.stderr });
    if (r.kind === "output") return outputChunk(r.output);
    throw new Error(r.kind === "rejected" || r.kind === "unavailable" ? r.reason : "the agent did not answer with the output");
  }

  can(what: Capability): boolean {
    if (what === "scenes" || what === "monitors") return this.last.kind === "connected";
    if (what === "refresh" || what === "measure") return this.last.kind === "connected" && this.last.peer.kind === "paired";
    if (what === "cursor" || what === "crossing") return this.last.kind === "connected" && this.last.peer.kind === "paired";
    if (what === "modules" || what === "machine" || what === "lock" || what === "share") return this.last.kind === "connected";
    return false;
  }

  stop(): void {}
}

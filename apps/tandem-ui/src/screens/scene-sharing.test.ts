// A scene can stop sharing the keyboard and mouse (T-381): the editor's control, what the saved
// scene carries and how the Desk shows that sharing is off because of the scene.
import { render, screen, within } from "@testing-library/svelte";
import userEvent from "@testing-library/user-event";
import { tick } from "svelte";
import { afterEach, describe, expect, it, vi } from "vitest";

import { STORE_KEY } from "../lib/context";
import { prefsOf } from "../lib/store/live";
import { sharedNow, stoppedByScene } from "../lib/sharing";
import { DemoSource, demoOptions } from "../lib/store/demo";
import { Store } from "../lib/store/store.svelte";
import type { Desk, SceneJson } from "../lib/model";
import Desktop from "./Desk.svelte";
import Scene from "./Scene.svelte";

afterEach(() => {
  vi.restoreAllMocks();
});

async function mountEditor() {
  const store = new Store(new DemoSource(demoOptions("demo&still")));
  await store.start();
  render(Scene, { props: { id: null }, context: new Map([[STORE_KEY, store]]) });
  await tick();
  return store;
}

describe("Sharing in the scene editor", () => {
  it("follows the desk by default and a pick goes into the saved scene", async () => {
    const store = await mountEditor();
    const group = within(screen.getByTestId("scene-sharing")).getByRole("radiogroup");
    expect(within(group).getByRole("radio", { name: "Follow the desk" })).toHaveAttribute("aria-checked", "true");

    await userEvent.type(screen.getByRole("textbox", { name: /Name/ }), "Only PC");
    await userEvent.click(within(group).getByRole("radio", { name: "Don’t share" }));
    const save = vi.spyOn(store, "saveScene").mockResolvedValue({ ok: true });
    await userEvent.click(screen.getByRole("button", { name: "Save" }));
    expect(save.mock.calls[0]![0].input_sharing).toBe("stop");
  });

  it("a scene left on the desk's choice is saved the way old ones were", async () => {
    const store = await mountEditor();
    await userEvent.type(screen.getByRole("textbox", { name: /Name/ }), "Plain");
    const save = vi.spyOn(store, "saveScene").mockResolvedValue({ ok: true });
    await userEvent.click(screen.getByRole("button", { name: "Save" }));
    expect("input_sharing" in save.mock.calls[0]![0]).toBe(false);
  });
});

describe("What the scene says about sharing", () => {
  const scene = (id: string, input_sharing?: SceneJson["input_sharing"]): SceneJson => ({ id, name: id.toUpperCase(), monitors: [], shortcut: [], ...(input_sharing ? { input_sharing } : {}) });
  const desk = (share: boolean): Desk => ({ machines: { a: null, b: null }, screens: [], arrangement: null, scenes: [scene("only-pc", "stop"), scene("both", "share"), scene("plain", "desk"), scene("old")], prefs: { cmd_ctrl: true, drag_files: true, share_input: share } });

  it("is the desk's switch unless the active scene decides", () => {
    for (const share of [true, false]) {
      expect(sharedNow(prefsOf(desk(share), null))).toBe(share);
      expect(sharedNow(prefsOf(desk(share), "plain"))).toBe(share);
      expect(sharedNow(prefsOf(desk(share), "old"))).toBe(share);
      expect(sharedNow(prefsOf(desk(share), "gone"))).toBe(share);
      expect(sharedNow(prefsOf(desk(share), "only-pc"))).toBe(false);
      expect(sharedNow(prefsOf(desk(share), "both"))).toBe(true);
    }
    expect(stoppedByScene(prefsOf(desk(true), "only-pc"))).toBe(true);
    expect(stoppedByScene(prefsOf(desk(false), null))).toBe(false);
    expect(prefsOf(desk(true), "only-pc").sceneName).toBe("ONLY-PC");
  });

  it("the Desk says that sharing is off because of the scene", async () => {
    const store = new Store(new DemoSource(demoOptions("demo&still")));
    await store.start();
    const base = store.desk;
    vi.spyOn(store, "desk", "get").mockReturnValue({ ...base, prefs: { ...base.prefs, sceneShare: "stop", sceneName: "Only FJ-PC" } });
    render(Desktop, { context: new Map([[STORE_KEY, store]]) });
    await tick();
    expect(screen.getAllByText(/Only FJ-PC/).length).toBeGreaterThan(0);
    expect(screen.getByRole("switch", { name: "Share keyboard and mouse" })).not.toBeChecked();
  });
});

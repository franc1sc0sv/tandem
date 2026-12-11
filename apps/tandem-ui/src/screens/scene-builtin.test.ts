// The scene editor lets each Mac's built-in display follow the scene (T-374).
import { render, screen, within } from "@testing-library/svelte";
import userEvent from "@testing-library/user-event";
import { tick } from "svelte";
import { afterEach, describe, expect, it, vi } from "vitest";

import { STORE_KEY } from "../lib/context";
import { DemoSource, demoOptions } from "../lib/store/demo";
import { Store } from "../lib/store/store.svelte";
import Scene from "./Scene.svelte";

afterEach(() => {
  vi.restoreAllMocks();
});

async function mount() {
  const store = new Store(new DemoSource(demoOptions("demo&still")));
  await store.start();
  render(Scene, { props: { id: null }, context: new Map([[STORE_KEY, store]]) });
  await tick();
  return store;
}

describe("Built-in display in a scene (T-374)", () => {
  it("only the Mac has the row, it follows the desk by default and a pick goes into the saved scene", async () => {
    const store = await mount();
    const mac = (["a", "b"] as const).find((id) => store.desk.machines[id]?.os === "macos")!;
    const pc = mac === "a" ? "b" : "a";
    expect(screen.queryByTestId(`scene-builtin-${pc}`)).toBeNull();
    const group = within(screen.getByTestId(`scene-builtin-${mac}`)).getByRole("radiogroup");
    expect(within(group).getByRole("radio", { name: "As the desk" })).toHaveAttribute("aria-checked", "true");

    await userEvent.type(screen.getByRole("textbox", { name: /Name/ }), "Mac alone");
    await userEvent.click(within(group).getByRole("radio", { name: "On" }));
    const save = vi.spyOn(store, "saveScene").mockResolvedValue({ ok: true });
    await userEvent.click(screen.getByRole("button", { name: "Save" }));
    expect(save).toHaveBeenCalledTimes(1);
    const scene = save.mock.calls[0]![0];
    expect(scene.builtin_display).toEqual({ [mac]: "extended", [pc]: null });
  });
});

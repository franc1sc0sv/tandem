<script lang="ts">
  // Arrangement (V3-Arrangement, D18): the screens at physical scale, centered by themselves; the panel of the
  // chosen one with its data, the 4-slot mini plan for the other machine and the alignment.
  // No X/Y. "Save" is a change of the shared desk (T-099). The screens can be dragged into an order
  // of the user's own (T-369), which the 4 slots (presets) only replace when clicked.
  import {
    ALIGNS,
    SIDES,
    SIDE_LABEL,
    SLOTS,
    alignLabels,
    dragTo,
    draw,
    fillOf,
    initialSelection,
    isCustom,
    isVertical,
    nudge,
    panelFor,
    placeOther,
    sameArrangement as same,
    systemOrderDiffers,
    wallOf,
    type Align,
    type Arrangement,
    type Edge,
    type LayoutScreen,
    type Side,
  } from "../lib/arrangement";
  import { useStore } from "../lib/context";
  import { formatHash } from "../lib/routes";
  import PageHeader from "../shell/PageHeader.svelte";
  import Button from "../ui/Button.svelte";
  import Card from "../ui/Card.svelte";
  import Chip from "../ui/Chip.svelte";
  import Icon from "../ui/Icon.svelte";
  import type { IconName } from "../ui/icons";
  import Segmented, { type SegOption } from "../ui/Segmented.svelte";

  const store = useStore();
  const desk = $derived(store.desk);

  /** What the user moved and has not saved yet; `null`: that of the desk. */
  let draft: Arrangement | null = $state(null);
  let picked: string | null = $state(null);
  let saving = $state(false);
  /** The desk arrangement as of saving, until the new one arrives: the draft stays. */
  let awaiting: Arrangement | null = $state(null);

  const arrangement = $derived(draft ?? desk.layout.arrangement);
  const layout = $derived({ screens: desk.layout.screens, arrangement });
  const drawing = $derived(draw(layout));
  const selected = $derived(picked !== null && layout.screens.some((s) => s.id === picked) ? picked : initialSelection(layout, desk.here));
  const panel = $derived(selected ? panelFor(layout, selected) : null);
  const byId = $derived(new Map(layout.screens.map((s) => [s.id, s])));

  const scene = $derived(desk.scenes.find((s) => s.id === desk.activeScene) ?? null);
  const machines = $derived((["a", "b"] as const).flatMap((m) => (desk.machines[m] ? [desk.machines[m]] : [])));
  const colorOf = (s: LayoutScreen) => (s.machine ? (desk.machines[s.machine]?.color ?? "#9a9da6") : "#6a6d76");

  const ALIGN_ICON: Record<"v" | "h", Record<Align, IconName>> = {
    v: { start: "align-top", center: "align-middle", end: "align-bottom" },
    h: { start: "align-left", center: "align-center", end: "align-right" },
  };
  const SLOT_ICON: Record<Side, IconName> = { up: "arrow-up", down: "arrow-down", left: "arrow-left", right: "arrow-right" };
  const alignOptions: SegOption[] = $derived.by(() => {
    const labels = alignLabels(arrangement.aSide);
    const icons = ALIGN_ICON[isVertical(arrangement.aSide) ? "v" : "h"];
    return ALIGNS.map((a) => ({ value: a, label: labels[a], icon: icons[a], iconStroke: 2 }));
  });

  function zOf(s: LayoutScreen): number {
    return !s.usable ? 0 : s.machine === "a" ? 2 : 1;
  }

  function boxStyle(id: string): string {
    const b = drawing.boxes.find((x) => x.id === id);
    const s = byId.get(id);
    if (!b || !s) return "";
    const pos = `left:${b.left}%;top:${b.top}%;width:${b.width}%;height:${b.height}%;z-index:${zOf(s)};`;
    if (!s.usable) return `${pos}border:1.5px dashed #6a6d76;background:transparent;opacity:.4;`;
    return `${pos}border:1.5px solid ${colorOf(s)};background:${fillOf(colorOf(s))};`;
  }

  const edgeStyle = (e: Edge) =>
    e.vertical ? `left:calc(${e.left}% - 1.5px);top:${e.top}%;width:3px;height:${e.length}%` : `left:${e.left}%;top:calc(${e.top}% - 1.5px);height:3px;width:${e.length}%`;

  const custom = $derived(isCustom(arrangement));
  const differs = $derived(systemOrderDiffers(layout).flatMap((m) => (desk.machines[m] ? [desk.machines[m]] : [])));

  // ---- Dragging the screens into a custom order (T-369) ----
  let stage: HTMLDivElement | null = $state(null);
  /** The screen being dragged and how far, in percent of the canvas. */
  let drag: { id: string; from: number; dx: number; moved: boolean } | null = $state(null);

  const pct = (clientX: number) => {
    const r = stage?.getBoundingClientRect();
    return r && r.width > 0 ? ((clientX - r.left) / r.width) * 100 : 0;
  };

  function grab(e: PointerEvent, s: LayoutScreen) {
    if (!s.usable || !s.machine || e.button !== 0) return;
    (e.currentTarget as HTMLElement).setPointerCapture?.(e.pointerId);
    drag = { id: s.id, from: pct(e.clientX), dx: 0, moved: false };
  }

  function follow(e: PointerEvent) {
    if (!drag) return;
    const dx = pct(e.clientX) - drag.from;
    drag = { ...drag, dx, moved: drag.moved || Math.abs(dx) > 1 };
  }

  function drop(e: PointerEvent) {
    const d = drag;
    drag = null;
    if (!d?.moved) return;
    const b = drawing.boxes.find((x) => x.id === d.id);
    if (!b) return;
    const next = dragTo(layout, drawing, d.id, b.left + b.width / 2 + d.dx);
    picked = d.id;
    if (next) {
      awaiting = null;
      draft = next;
    }
    e.preventDefault();
  }

  function keys(e: KeyboardEvent, s: LayoutScreen) {
    if (e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
    const next = nudge(layout, s.id, e.key === "ArrowLeft" ? -1 : 1);
    e.preventDefault();
    if (!next) return;
    awaiting = null;
    draft = next;
  }

  function place(slot: Side) {
    const m = panel?.screen.machine;
    if (!m) return;
    awaiting = null;
    draft = placeOther(arrangement, m, slot);
  }

  function setAlign(v: string) {
    const align = ALIGNS.find((a) => a === v);
    if (!align) return;
    awaiting = null;
    draft = { ...arrangement, align };
  }

  async function save() {
    saving = true;
    const before = desk.layout.arrangement;
    const mine = arrangement;
    const r = await store.setArrangement(mine);
    saving = false;
    if (!r.ok) return;
    // The agent answers before the new `Desk` arrives: until then what was saved keeps showing.
    const now = desk.layout.arrangement;
    if (!same(now, before) || same(now, mine)) draft = null;
    else awaiting = before;
  }

  // Another arrangement of the desk arrived (the saved one, or one from the other machine): the draft is no longer needed.
  $effect(() => {
    const now = desk.layout.arrangement;
    if (awaiting && !same(now, awaiting)) {
      draft = null;
      awaiting = null;
    }
  });

  const crossHref = formatHash({ screen: "crossing" });
</script>

<div class="page">
  <PageHeader title="Arrangement" search={false}>
    {#snippet actions()}
      {#if scene}
        <Chip dot={false} style="height:30px;box-sizing:border-box"
          ><Icon name="play" size={13} color={(scene.shows ? desk.machines[scene.shows]?.color : null) ?? "#9a9da6"} />{scene.name}</Chip
        >
      {/if}
      <Button icon="cursor" href={crossHref} disabled={!store.can("crossing")} style="--btn-h:38px;--btn-px:15px">Test crossing</Button>
      <Button icon="check" variant="pri" disabled={saving} onclick={save} style="--btn-h:38px;--btn-px:15px">Save</Button>
    {/snippet}
  </PageHeader>

  <div class="row">
    <Card tag="section" label="Arrangement canvas" class="canvas">
      <div class="board">
        <div class="stage" style="aspect-ratio:{drawing.aspect}" bind:this={stage}>
          {#each layout.screens as s (s.id)}
            <button
              type="button"
              class="scr"
              class:on={s.id === selected}
              class:dragging={drag?.id === s.id && drag.moved}
              style="{boxStyle(s.id)}{drag?.id === s.id && drag.moved ? `transform:translateX(${(drag.dx / 100) * (stage?.clientWidth ?? 0)}px);` : ''}"
              aria-pressed={s.id === selected}
              aria-roledescription={s.usable && s.machine ? "draggable screen" : undefined}
              onclick={() => (picked = s.id)}
              onpointerdown={(e) => grab(e, s)}
              onpointermove={follow}
              onpointerup={drop}
              onpointercancel={() => (drag = null)}
              onkeydown={(e) => keys(e, s)}
            >
              <b>{s.name}</b>
              <span class="mono res">{s.usable ? s.res : "disconnected"}</span>
            </button>
          {/each}
          {#each drawing.edges as e, i (i)}<div class="xedge" style={edgeStyle(e)}></div>{/each}
        </div>
        <div class="legend">
          {#each machines as m (m.id)}
            <span class="li"><span class="sw" style="border-color:{m.color}"></span>{m.name}</span>
          {/each}
          {#if drawing.edge}<span class="li"><span class="ln"></span>{drawing.edges.length > 1 ? "Crossing edges" : "Crossing edge"}</span>{/if}
          <!-- Only with a custom order: the preset view stays the mockup's (V3-Arrangement). -->
          {#if custom}<span class="li hint">Custom order · drag a screen to move it</span>{/if}
        </div>
      </div>
    </Card>

    {#if panel}
      {@const s = panel.screen}
      {#key s.id}
        <Card tag="section" label="Selected screen" class="panel">
          <div class="who">
            <div class="thumb"><div style="background:{s.usable ? wallOf(colorOf(s)) : 'repeating-linear-gradient(45deg,#17181c 0 6px,#121316 6px 12px)'}"></div></div>
            <div class="names">
              <b>{s.name}</b>
              <span class="mut line"><span class="dot" style="background:{s.usable ? colorOf(s) : '#4a4d55'}"></span>{s.line}</span>
            </div>
          </div>

          <div class="facts">
            <div class="fact">
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" aria-hidden="true"><rect x="3" y="5" width="18" height="12" rx="2"></rect><path d="M8 21h8"></path></svg><span
                class="mut k">Size</span
              ><span class="mono">{s.size}</span>
            </div>
            <div class="fact">
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" aria-hidden="true"><path d="M4 8V4h4M20 8V4h-4M4 16v4h4M20 16v4h-4"></path></svg><span class="mut k"
                >Resolution</span
              ><span class="mono">{s.res}</span>
            </div>
            <div class="fact">
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" aria-hidden="true"><path d="M21 21H3V3"></path><path d="M7 14l4-4 3 3 5-6"></path></svg><span class="mut k"
                >Aspect ratio</span
              ><span class="mono">{s.ratio}</span>
            </div>
            <div class="fact">
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" aria-hidden="true"><circle cx="11" cy="11" r="7"></circle><path d="m20 20-3.5-3.5M8 11h6M11 8v6"></path></svg><span
                class="mut k">Scale</span
              ><span class="mono">{s.scale}</span>
            </div>
          </div>

          {#if custom}
            <div class="custom" role="status">
              <Icon name="check" size={14} stroke={2} />Custom order: it stays until you pick a side below.
            </div>
          {/if}
          {#each differs as m (m.id)}
            <div class="locked"><Icon name="warn" size={16} stroke={2} />{m.name} has these screens in another order in its display settings: between them the cursor follows the system.</div>
          {/each}

          {#if panel.other}
            {@const o = panel.other}
            {@const slot = SLOTS[panel.shown]}
            <div class="group">
              <span class="lbl">{panel.question}</span>
              <div class="pad" role="radiogroup" aria-label={panel.question}>
                <div class="ref" style="border:1.5px solid {colorOf(s)};background:{fillOf(colorOf(s))}">{s.short}</div>
                {#each SIDES as side (side)}
                  {@const p = SLOTS[side]}
                  <button
                    type="button"
                    role="radio"
                    class="slot"
                    style="left:{p.left}%;top:{p.top}%;width:{p.width}%;height:{p.height}%"
                    aria-label={SIDE_LABEL[side]}
                    aria-checked={!custom && panel.shown === side}
                    onclick={() => place(side)}><Icon name={SLOT_ICON[side]} size={15} stroke={2.2} /></button
                  >
                {/each}
                <div class="mpos" style="left:{slot.left}%;top:{slot.top}%;width:{slot.width}%;height:{slot.height}%;border:1.5px solid {colorOf(o)};background:{fillOf(colorOf(o))}">
                  {o.short}
                </div>
              </div>
            </div>
            <div class="group">
              <span class="lbl">Alignment</span>
              <Segmented options={alignOptions} value={arrangement.align} label="Alignment" onchange={setAlign} />
            </div>
          {:else if !s.usable}
            <div class="locked"><Icon name="warn" size={16} stroke={2} />Unsupported: it does not take part in the arrangement.</div>
          {:else}
            <div class="locked"><Icon name="warn" size={16} stroke={2} />The other machine has no screens connected: there is no arrangement to edit.</div>
          {/if}
        </Card>
      {/key}
    {/if}
  </div>
</div>

<style>
  .page {
    display: flex;
    flex-direction: column;
    gap: 16px;
    flex: 1;
  }
  .row {
    display: flex;
    gap: 14px;
    flex-wrap: wrap;
    align-items: stretch;
  }
  .page :global(.card.canvas) {
    flex: 999 1 562px;
    min-width: 0;
    padding: 0;
    animation: none;
  }
  .board {
    position: relative;
    height: 100%;
    min-height: 440px;
    background-color: #0b0c0e;
    background-image: radial-gradient(#1c1e23 1px, transparent 1px);
    background-size: 20px 20px;
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 0 18px 30px;
    box-sizing: border-box;
  }
  .stage {
    position: relative;
    width: 100%;
  }
  /* Bouncy curve of the mockup: the screens and the edge slide to the new arrangement. */
  .scr {
    position: absolute;
    box-sizing: border-box;
    border-radius: 8px;
    font: inherit;
    color: #e8e8eb;
    cursor: grab;
    display: flex;
    flex-direction: column;
    justify-content: flex-end;
    align-items: flex-start;
    padding: 10px;
    text-align: left;
    gap: 2px;
    overflow: hidden;
    line-height: 1.3;
    transition:
      left 0.5s cubic-bezier(0.3, 1.2, 0.5, 1),
      top 0.5s cubic-bezier(0.3, 1.2, 0.5, 1),
      width 0.5s cubic-bezier(0.3, 1.2, 0.5, 1),
      height 0.5s cubic-bezier(0.3, 1.2, 0.5, 1),
      box-shadow 0.25s;
  }
  .scr:hover {
    box-shadow: 0 0 0 3px rgba(232, 232, 235, 0.1);
  }
  .scr.on {
    box-shadow: 0 0 0 3px rgba(232, 232, 235, 0.18);
  }
  .scr:focus-visible {
    outline: 2px solid #7aa7e6;
    outline-offset: 2px;
  }
  .scr b,
  .scr span {
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    max-width: 100%;
  }
  .scr b {
    font-weight: 600;
    font-size: 13px;
  }
  .res {
    font-size: 11px;
    color: #c4c6cc;
  }
  .scr.dragging {
    transition: box-shadow 0.25s;
    cursor: grabbing;
    z-index: 5 !important;
    box-shadow: 0 0 0 3px rgba(232, 232, 235, 0.22);
  }
  .hint {
    color: #6f727b;
  }
  .custom {
    display: flex;
    align-items: center;
    gap: 8px;
    font-size: 12.5px;
    color: #b9bcc4;
  }
  .xedge {
    position: absolute;
    background: #6cc59a;
    border-radius: 2px;
    transition:
      left 0.5s cubic-bezier(0.3, 1.2, 0.5, 1),
      top 0.5s cubic-bezier(0.3, 1.2, 0.5, 1),
      width 0.5s cubic-bezier(0.3, 1.2, 0.5, 1),
      height 0.5s cubic-bezier(0.3, 1.2, 0.5, 1);
    animation: gl 1.6s ease-in-out infinite;
  }
  .legend {
    position: absolute;
    left: 16px;
    bottom: 14px;
    display: flex;
    gap: 14px;
    font-size: 11.5px;
    color: #9a9da6;
  }
  .li {
    display: flex;
    align-items: center;
    gap: 6px;
  }
  .sw {
    width: 10px;
    height: 10px;
    border-radius: 3px;
    border: 1.5px solid;
    box-sizing: content-box;
  }
  .ln {
    width: 10px;
    height: 3px;
    border-radius: 2px;
    background: #6cc59a;
  }

  .page :global(.card.panel) {
    flex: 1 1 314px;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 18px;
    animation: fd 0.35s ease-out;
  }
  .who {
    display: flex;
    align-items: center;
    gap: 12px;
  }
  .thumb {
    width: 54px;
    height: 30px;
    border-radius: 6px;
    padding: 3px;
    background: #0b0c0e;
    border: 1px solid #31343b;
    box-sizing: border-box;
    flex: none;
  }
  .thumb > div {
    width: 100%;
    height: 100%;
    border-radius: 3px;
  }
  .names {
    display: flex;
    flex-direction: column;
    gap: 3px;
    min-width: 0;
  }
  .names b {
    font-weight: 600;
  }
  .line {
    display: flex;
    align-items: center;
    gap: 6px;
    font-size: 12px;
  }
  .dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
  }
  .mut {
    color: #9a9da6;
  }
  .mono {
    font-family: "JetBrains Mono", ui-monospace, monospace;
  }
  .facts {
    display: flex;
    flex-direction: column;
  }
  .fact {
    display: flex;
    align-items: center;
    gap: 10px;
    font-size: 13px;
    padding: 8px 0;
    border-top: 1px solid #1f2126;
  }
  .fact:first-child {
    border-top: 0;
  }
  .fact :global(svg) {
    width: 15px;
    height: 15px;
    color: #80838d;
    flex: none;
  }
  .k {
    flex: 1;
  }
  .group {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  .lbl {
    font-size: 12px;
    color: #9a9da6;
  }
  .pad {
    position: relative;
    height: 150px;
    border-radius: 12px;
    background-color: #0f1013;
    background-image: radial-gradient(#1a1c21 1px, transparent 1px);
    background-size: 12px 12px;
    border: 1px solid #25272d;
  }
  .ref {
    position: absolute;
    left: 31%;
    top: 35%;
    width: 38%;
    height: 30%;
    box-sizing: border-box;
    border-radius: 6px;
    display: grid;
    place-items: center;
    font-size: 11.5px;
    font-weight: 600;
    color: #e8e8eb;
  }
  .slot {
    position: absolute;
    box-sizing: border-box;
    border: 1.5px dashed #31343b;
    border-radius: 6px;
    background: transparent;
    cursor: pointer;
    color: #6a6d76;
    display: grid;
    place-items: center;
    padding: 0;
    transition:
      border-color 0.2s,
      color 0.2s,
      background 0.2s,
      transform 0.25s cubic-bezier(0.3, 1.5, 0.5, 1);
  }
  .slot:hover {
    border-color: #5b8fd4;
    color: #c3d8f6;
    background: rgba(122, 167, 230, 0.07);
    transform: scale(1.05);
  }
  .slot:focus-visible {
    outline: 2px solid #7aa7e6;
    outline-offset: 2px;
  }
  /* The other machine's token slides to the chosen slot. */
  .mpos {
    position: absolute;
    box-sizing: border-box;
    border-radius: 6px;
    display: grid;
    place-items: center;
    font-size: 11px;
    font-weight: 600;
    color: #fff;
    pointer-events: none;
    transition:
      left 0.45s cubic-bezier(0.3, 1.3, 0.5, 1),
      top 0.45s cubic-bezier(0.3, 1.3, 0.5, 1),
      width 0.45s cubic-bezier(0.3, 1.3, 0.5, 1),
      height 0.45s cubic-bezier(0.3, 1.3, 0.5, 1);
    animation: gl2 2s ease-in-out infinite;
  }
  .locked {
    display: flex;
    gap: 10px;
    align-items: center;
    padding: 12px 14px;
    border-radius: 10px;
    border: 1px dashed #4a3e26;
    color: #e6c48f;
    font-size: 12.5px;
  }
  @keyframes gl {
    0%,
    100% {
      box-shadow: 0 0 0 0 rgba(108, 197, 154, 0.5);
    }
    50% {
      box-shadow: 0 0 12px 3px rgba(108, 197, 154, 0.35);
    }
  }
  @keyframes gl2 {
    0%,
    100% {
      box-shadow: 0 0 0 0 rgba(122, 167, 230, 0.4);
    }
    50% {
      box-shadow: 0 0 0 5px rgba(122, 167, 230, 0);
    }
  }
  @keyframes fd {
    from {
      opacity: 0;
      transform: translateX(6px);
    }
    to {
      opacity: 1;
      transform: none;
    }
  }
</style>

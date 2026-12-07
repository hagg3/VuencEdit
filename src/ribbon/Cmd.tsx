/**
 * The only way a ribbon tab renders a command (UI redesign r3, 14.6; commands sub-plan §4).
 *
 * Each wrapper takes a registry id and nothing about *behaviour*: label, icon, family hue, tooltip,
 * shortcut, enabled state, armed state and the click handler all come from `COMMAND_META` +
 * `bindCommands`. What a tab still decides is *presentation* — tier, `full`, a shorter placement
 * label, a badge. `eslint.config.js` forbids importing the raw button primitives into
 * `ribbon/tabs/**`, so a hand-rolled button there is a lint error, and `bind.ts`'s `satisfies`
 * makes an unbound id a type error.
 *
 * **Meaning decides the look (53.9).** A `toggle` with an `exclusive` set (3D mode, map view) is a pressed
 * button (`Cmd`/`CmdSmall`) or a `CmdSegmented`; an *option or view toggle* (no `exclusive`) is a
 * `CmdCheck`, or a ✓ row in a menu. A button wrapper given an option toggle is a dev error and
 * `commands.test.ts` greps the tabs for it.
 *
 * Every wrapper is a `display: contents` span carrying `data-cmd`: layout is untouched (the button
 * still participates in its parent's grid/flex exactly as before) and ⌘K's reveal finds the
 * control with one `querySelector`.
 */
import { createContext, useContext, type ReactNode } from "react";
import { isOptionToggle, meta, type CommandFamily, type CommandId } from "../commands/meta";
import type { CommandBinding } from "../commands/types";
import { formatChord } from "../commands/keys";
import { tipFromCommand } from "./screenTip";
import type { Tier } from "./layout";
import type { IconName } from "./icons";
import {
  Check, CommandButton, DropdownButton, IconButton, MenuItem, Segmented, SmallButton, SmallSplitButton, SplitButton, usePopupGroupClose,
} from "./primitives";
import { ACCENT, EXCLUSIVE_ACCENT } from "./tokens";

const BindingsCtx = createContext<Record<CommandId, CommandBinding> | null>(null);
export const CommandBindingsProvider = BindingsCtx.Provider;
/** Where a click on a disabled button sends its reason (22.5) — the Ribbon's `onNotice`, the same
 *  sink ⌘K uses for a disabled command. */
const NoticeCtx = createContext<((text: string) => void) | null>(null);
export const CommandNoticeProvider = NoticeCtx.Provider;

function useAllBindings(): Record<CommandId, CommandBinding> {
  const all = useContext(BindingsCtx);
  if (!all) throw new Error("<Cmd> outside <CommandBindingsProvider>");
  return all;
}

export function useBinding(id: CommandId): CommandBinding {
  return useAllBindings()[id];
}

/** Dev guard: an option toggle must be a check, never a button (see `isOptionToggle`). */
function guardButton(id: CommandId) {
  if (import.meta.env.DEV && isOptionToggle(id)) {
    console.error(`[ribbon] ${id} is an option toggle: render it with <CmdCheck>, not a button wrapper`);
  }
}

export const FAMILY_ACCENT: Record<CommandFamily, string | undefined> = {
  primary: ACCENT.primary, warm: ACCENT.warm, selection: ACCENT.selection,
  clipboard: ACCENT.clipboard, violet: ACCENT.violet, danger: undefined,
};

/** Everything a button primitive needs, resolved from the registry. `close` is the enclosing
 *  `popup` group's (`usePopupGroupClose`): running a command from a group popup dismisses it. */
function resolve(id: CommandId, b: CommandBinding, o: Placement, close: (() => void) | null, notify: ((text: string) => void) | null) {
  const m = meta(id);
  const base = o.label ?? b.shortOverride ?? b.labelOverride ?? m.short ?? m.label;
  const label = base.replace(/…$/, "");
  const chord = m.keys?.[0];
  const help = b.titleOverride ?? m.title ?? m.label;
  const title = b.enabled !== true ? b.enabled : chord ? `${help} (${formatChord(chord)})` : help;
  // ScreenTip (53.7): name + shortcut, a one-line description, and the disabled reason on its own line.
  const tip = tipFromCommand({ name: m.label, shortcut: chord ? formatChord(chord) : undefined, help, reason: b.enabled !== true ? b.enabled : null });
  return {
    label, title, tip,
    icon: (o.icon ?? m.icon) as IconName | undefined,
    active: o.active ?? !!b.armed,
    // aria-pressed on every toggle/tool button (53.9); a plain action has none.
    pressed: m.kind === "tool" || m.kind === "toggle" ? (o.active ?? !!b.armed) : undefined,
    disabled: b.enabled !== true,
    accent: (m.exclusive ? EXCLUSIVE_ACCENT[m.exclusive] : undefined) ?? (m.family ? FAMILY_ACCENT[m.family] : undefined),
    tone: m.family === "danger" ? ("danger" as const) : undefined,
    onClick: () => { b.run(); if (b.enabled === true) close?.(); },
    onDisabledClick: () => { if (b.enabled !== true) notify?.(b.enabled); },
  };
}

/** Presentation a placement may choose. Behaviour is never a placement's call. */
interface Placement {
  /** A shorter label for this spot ("Pick" for the Eyedropper on Draw). */
  label?: string;
  /** `CmdMenuItem` only: force the mark (`check` = option, `dot` = one of a set); default follows the registry. */
  mark?: "check" | "dot";
  /** Override the armed look (a split button's face is "active" for its whole family). */
  active?: boolean;
  icon?: IconName;
  /** Suppress the visible label (icon-only placement). Tooltip/aria-label, ⌘K and Help keep the
   *  full registry label — this only affects what a `CmdSmall` renders inline. */
  iconOnly?: boolean;
}

function Mark({ id, children }: { id: CommandId; children: ReactNode }) {
  return <span data-cmd={id} style={{ display: "contents" }}>{children}</span>;
}

/**
 * Large at `full` tier, small row at `medium` — `CommandButton` from the registry.
 *
 * ⚠️ **Keycaps are `full`-tier only** (Stage 14.7, plan §5.7 step 3): a small/medium row already
 * shows its shortcut in the tooltip, and `CommandButton` would drop a `keycap` on a `SmallButton`
 * anyway — the `tier === "full"` check here just avoids formatting a chord nobody will render.
 */
export function Cmd({ id, tier = "full", full, badge, ...o }: Placement & { id: CommandId; tier?: Tier; full?: boolean; badge?: ReactNode }) {
  guardButton(id);
  const r = resolve(id, useBinding(id), o, usePopupGroupClose(), useContext(NoticeCtx));
  const chord = meta(id).keys?.[0];
  const keycap = tier === "full" && chord ? formatChord(chord) : undefined;
  return <Mark id={id}><CommandButton {...r} icon={r.icon ?? "more"} tier={tier} full={full} badge={badge} keycap={keycap} /></Mark>;
}

export function CmdSmall({ id, full, badge, ...o }: Placement & { id: CommandId; full?: boolean; badge?: ReactNode }) {
  guardButton(id);
  const r = resolve(id, useBinding(id), o, usePopupGroupClose(), useContext(NoticeCtx));
  return <Mark id={id}><SmallButton {...r} full={full} badge={badge} iconOnly={o.iconOnly} /></Mark>;
}

export function CmdIcon({ id, ...o }: Placement & { id: CommandId }) {
  guardButton(id);
  const r = resolve(id, useBinding(id), o, usePopupGroupClose(), useContext(NoticeCtx));
  return <Mark id={id}><IconButton {...r} icon={r.icon ?? "more"} /></Mark>;
}

/** A split button whose face is `id` and whose menu the tab supplies (usually `CmdMenuItem`s).
 *  `small` renders it as a small row (`full`/`badge` as on `CmdSmall`) for a column of small buttons. */
export function CmdSplit({ id, menuTitle, menu, small, full, badge, ...o }: Placement & {
  id: CommandId; menuTitle: string; menu: () => ReactNode; small?: boolean; full?: boolean; badge?: ReactNode;
}) {
  guardButton(id);
  const r = resolve(id, useBinding(id), o, usePopupGroupClose(), useContext(NoticeCtx));
  if (small) return <Mark id={id}><SmallSplitButton {...r} full={full} badge={badge} menuTitle={menuTitle} menu={menu} /></Mark>;
  return <Mark id={id}><SplitButton {...r} icon={r.icon ?? "more"} menuTitle={menuTitle} menu={menu} /></Mark>;
}

/**
 * A dropdown opener. `id` may be a `kind: "menu"` command (the opener *is* the command, e.g. Paste
 * Mode) or a real command whose face it shows (the Shape dropdown at medium tier).
 */
export function CmdDropdown({ id, full, menu, ...o }: Placement & { id: CommandId; full?: boolean; menu: () => ReactNode }) {
  guardButton(id);
  const r = resolve(id, useBinding(id), o, usePopupGroupClose(), useContext(NoticeCtx));
  return <Mark id={id}><DropdownButton {...r} full={full} menu={menu} /></Mark>;
}

export function CmdMenuItem({ id, after, ...o }: Placement & { id: CommandId; after?: ReactNode }) {
  const b = useBinding(id);
  const r = resolve(id, b, o, usePopupGroupClose(), useContext(NoticeCtx));
  const chord = meta(id).keys?.[0];
  const m = meta(id);
  const text = (o.label ?? b.shortOverride ?? b.labelOverride ?? m.short ?? m.label).replace(/…$/, "");
  // ✓ on an option, ● on the chosen one of a set (tools, exclusive toggles) — 53.9.
  const mark = o.mark ?? (m.kind === "toggle" ? (m.exclusive ? "dot" : "check") : m.kind === "tool" ? "dot" : undefined);
  return (
    <Mark id={id}>
      <MenuItem label={after ? <>{text} {after}</> : text} icon={r.icon} active={r.active} mark={mark}
        disabled={r.disabled} title={r.title} onClick={r.onClick} onDisabledClick={r.onDisabledClick} danger={r.tone === "danger"}
        shortcut={chord ? formatChord(chord) : undefined} />
    </Mark>
  );
}

/**
 * A non-button control (slider, segmented set, field, picker chip) that ⌘K should be able to
 * reveal and focus. The control keeps its own props; this only marks it.
 */
export function CmdSetting({ id, children }: { id: CommandId; children: ReactNode }) {
  return <Mark id={id}>{children}</Mark>;
}


/**
 * An option or view toggle as a check box (53.9): fixed label, state in the box, the registry's tooltip,
 * disabled-with-reason like every `<Cmd>`. `iconOnly` draws the box alone (the options bar's compact
 * zone); the registry label stays its accessible name. A multi-select such as the tree types goes
 * through here too: the binding refuses the change that would leave none on.
 */
export function CmdCheck({ id, iconOnly, badge, ...o }: Pick<Placement, "label"> & { id: CommandId; iconOnly?: boolean; badge?: ReactNode }) {
  const b = useBinding(id);
  const notify = useContext(NoticeCtx);
  const r = resolve(id, b, o, null, notify);
  return (
    <Mark id={id}>
      <Check checked={!!b.armed} onChange={() => b.run()} label={badge ? <>{r.label} {badge}</> : r.label} hideLabel={iconOnly}
        ariaLabel={iconOnly ? meta(id).label : undefined}
        title={r.title} tip={r.tip} disabled={r.disabled} onDisabledClick={r.onDisabledClick} />
    </Mark>
  );
}

/**
 * A one-of-N set of registry toggles as a segmented control (53.9): Classic/Smooth, Legacy/New Dawn.
 * Each option is a command (so ⌘K and the shortcut table still list it); the armed one is selected,
 * and a gate shared by the set (Shadows off) greys the whole control with its reason.
 */
export function CmdSegmented({ ids, ariaLabel, label }: { ids: readonly CommandId[]; ariaLabel: string; label?: string }) {
  const all = useAllBindings();
  const blocked = ids.map(i => all[i].enabled).find(e => e !== true);
  const cur = ids.find(i => all[i].armed) ?? null;
  const set = meta(ids[0]).exclusive;
  return (
    <>
      {ids.reduceRight<ReactNode>((inner, i) => <Mark id={i}>{inner}</Mark>,
        <Segmented<string> ariaLabel={ariaLabel} label={label} value={cur ?? ""} accent={set ? EXCLUSIVE_ACCENT[set] : undefined}
          disabled={blocked !== undefined} why={blocked}
          onChange={v => { const t = ids.find(i => i === v); if (t) all[t].run(); }}
          options={ids.map(i => ({ id: i as string, label: meta(i).short ?? meta(i).label, title: meta(i).title ?? meta(i).label }))} />)}
    </>
  );
}

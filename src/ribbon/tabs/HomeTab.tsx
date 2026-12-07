/**
 * HOME — what you touch constantly. The mockup is normative for this tab.
 *
 * Clipboard · Navigation · Editing · Set Point. The old World readout moved to the
 * top bar's world pill and Create moved into the application menu, which is what freed the width
 * for a real command hierarchy here.
 */
import { useMemo } from "react";
import { contentTier } from "../layout";
import { tabMetrics, specWidth, solveRow } from "../specs";
import { useRibbon } from "../context";
import { Cmd, CmdMenuItem, CmdSmall } from "../Cmd";
import { Col, Group, GroupDivider, MoreChevron } from "../primitives";
import { GROUP_CONTENT_H } from "../tokens";

/** Declared widths feed the pure solver (`ribbon/specs.ts`); the dev-mode `ResizeObserver` in `Group` warns on drift. */
const SPECS = tabMetrics("home");
const W = (g: string) => specWidth("home", g);

export default function HomeTab() {
  const { bodyWidth } = useRibbon();
  const tier = useMemo(() => solveRow(SPECS, bodyWidth), [bodyWidth]);

  return (
    <>
      {/* ── Clipboard ─────────────────────────────────────────────────────── */}
      <Group id="clipboard" label="Clipboard" tier={tier.clipboard} declaredWidth={W("clipboard")} icon="paste">
        <Cmd id="home.clipboard.paste" tier={contentTier(tier.clipboard)} />
        <Col style={{ justifyContent: "center", height: GROUP_CONTENT_H }}>
          <CmdSmall id="home.clipboard.cut" full />
          <CmdSmall id="home.clipboard.copy" full />
        </Col>
      </Group>
      <GroupDivider />

      {/* ── Navigation ────────────────────────────────────────────────────── */}
      <Group id="navigation" label="Navigation" tier={tier.navigation} declaredWidth={W("navigation")} icon="pan">
        <Cmd id="home.navigation.pan" tier={contentTier(tier.navigation)} />
        <Cmd id="home.navigation.select" tier={contentTier(tier.navigation)} />
        <Cmd id="home.navigation.wand" tier={contentTier(tier.navigation)} />
        <MoreChevron title="More selection tools">
          {() => (<>
            <CmdMenuItem id="home.navigation.lasso" />
            <CmdMenuItem id="home.navigation.polyselect" />
            <CmdMenuItem id="home.navigation.wandMatch" />
          </>)}
        </MoreChevron>
      </Group>
      <GroupDivider />

      {/* ── Editing ───────────────────────────────────────────────────────── */}
      <Group id="editing" label="Editing" tier={tier.editing} declaredWidth={W("editing")} icon="select">
        <Cmd id="home.selection.delete" tier={contentTier(tier.editing)} label="Delete" />
        <Cmd id="home.selection.fill" tier={contentTier(tier.editing)} />
        <Col style={{ justifyContent: "center", height: GROUP_CONTENT_H }}>
          <CmdSmall id="selection.modify.selectAll" full />
          <CmdSmall id="home.selection.clear" full />
        </Col>
      </Group>
      <GroupDivider />

      {/* ── Set Point ─────────────────────────────────────────────────────── */}
      <Group id="setpoint" label="Set Point" tier={tier.setpoint} declaredWidth={W("setpoint")} icon="home">
        <Cmd id="home.setpoint.home" tier="full" />
        <Cmd id="home.setpoint.start" tier="full" />
      </Group>
    </>
  );
}

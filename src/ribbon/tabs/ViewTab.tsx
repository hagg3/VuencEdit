/**
 * VIEW — changes what you see, never the world data.
 *
 * The z-slice / cutaway-cap slider is no longer a ribbon group (Stage 16.6): it's the Cutaway /
 * Z-slice context panel (`windows/modePanels.tsx`), so this tab's solver input is static.
 */
import { useMemo } from "react";
import { contentTier } from "../layout";
import { tabMetrics, specWidth, solveRow } from "../specs";
import { useRibbon } from "../context";
import { TextureGroup } from "../PaletteGroup";
import { Cmd, CmdCheck, CmdSmall } from "../Cmd";
import { Badge, Col, Group, GroupDivider } from "../primitives";
import { GROUP_CONTENT_H } from "../tokens";

const SPECS = tabMetrics("view");
const W = (g: string) => specWidth("view", g);

export default function ViewTab() {
  const { p, bodyWidth } = useRibbon();
  const tier = useMemo(() => solveRow(SPECS, bodyWidth), [bodyWidth]);

  const big = contentTier(tier.mapview);

  return (
    <>
      {/* ── Map View ──────────────────────────────────────────────────────── */}
      <Group id="mapview" label="Map View" tier={tier.mapview} declaredWidth={W("mapview")} icon="topdown">
        <Cmd id="view.mapview.topdown" tier={big} />
        <Cmd id="view.mapview.zslice" tier={big} />
        <Cmd id="view.mapview.cutaway" tier={big} />
        {/* Relief (13.2) is a shading option layered on the map, not a fourth mode. */}
        <Col style={{ justifyContent: "center", height: GROUP_CONTENT_H }}>
          <CmdCheck id="view.render.relief" />
        </Col>
      </Group>
      <GroupDivider />

      {/* ── Zoom ──────────────────────────────────────────────────────────── */}
      <Group id="zoom" label="Zoom" tier={tier.zoom} declaredWidth={W("zoom")} icon="fit">
        <Cmd id="view.zoom.fit" tier={contentTier(tier.zoom)} />
        <Col style={{ justifyContent: "center", height: GROUP_CONTENT_H }}>
          <CmdSmall id="view.zoom.selection" full iconOnly />
          <CmdSmall id="view.zoom.in" full iconOnly />
          <CmdSmall id="view.zoom.out" full iconOnly />
        </Col>
      </Group>
      <GroupDivider />

      {/* ── Guides (Stage 42.1) ───────────────────────────────────────────── */}
      <Group id="guides" label="Guides" tier={tier.guides} declaredWidth={W("guides")} icon="tiled">
        <Col style={{ justifyContent: "center", height: GROUP_CONTENT_H }}>
          <CmdCheck id="view.guides.blockGrid" />
          <CmdCheck id="view.guides.chunkGrid" />
          <CmdCheck id="view.guides.crosshair" />
        </Col>
      </Group>
      <GroupDivider />

      {/* ── Layout (Stage 14.4) ───────────────────────────────────────────── */}
      <Group id="layout" label="Layout" tier={tier.layout} declaredWidth={W("layout")} icon="windows">
        <Cmd id="view.layout.swap" tier={contentTier(tier.layout)} />
        <Col style={{ justifyContent: "center", height: GROUP_CONTENT_H }}>
          <CmdSmall id="view.layout.reset" full />
        </Col>
      </Group>
      <GroupDivider />

      {/* ── Windows (Stage 14.4, +lens 14.9) ─────────────────────────────── */}
      <Group id="windows" label="Windows" tier={tier.windows} declaredWidth={W("windows")} icon="windows">
        <Col style={{ justifyContent: "center", height: GROUP_CONTENT_H }}>
          <CmdCheck id="view.windows.view3d" />
          <CmdCheck id="view.windows.hotbar" />
          <CmdCheck id="view.windows.lens" />
        </Col>
        <Col style={{ justifyContent: "center", height: GROUP_CONTENT_H }}>
          <CmdCheck id="view.windows.tools" />
          <CmdCheck id="view.windows.signs" />
        </Col>
      </Group>
      <GroupDivider />

      {/* ── Template ──────────────────────────────────────────────────────── */}
      <Group id="template" label={<>Template <Badge /></>} name="Template" tier={tier.template} declaredWidth={W("template")} icon="template">
        <Col style={{ justifyContent: "center", height: GROUP_CONTENT_H }}>
          <CmdSmall id="view.template.load" full
            badge={p.templateLoaded ? <Badge tone="ok" style={{ marginLeft: "auto" }} /> : undefined} />
          <CmdCheck id="view.template.overlay" />
          <CmdCheck id="view.template.ghost" />
        </Col>
      </Group>
      <GroupDivider />

      {/* ── Textures — one shared component, mirrored on the 3D tab ───────── */}
      <TextureGroup tier={tier.textures} declaredWidth={W("textures")} />
    </>
  );
}

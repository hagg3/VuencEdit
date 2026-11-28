import { useState } from "react";
import { IconButton, TextField } from "../ribbon/primitives";
import { SEED_MAX_BYTES, clampUtf8, effectiveSeed, rollSeed } from "./seed";

/** The Classic seed field's state: typed text, the rolled placeholder, and the seed they mean. */
export function useSeedField() {
  const [text, setText] = useState("");
  const [rolled, setRolled] = useState(() => rollSeed());
  return {
    text, rolled,
    setText: (s: string) => setText(clampUtf8(s, SEED_MAX_BYTES)),
    reroll: () => { setText(""); setRolled(rollSeed()); },
    seed: effectiveSeed(text, rolled),
  };
}

/** The seed input + dice, shared by New World, Materialize and Expand World. */
export default function SeedField({ field }: { field: ReturnType<typeof useSeedField> }) {
  return (
    <div style={{ display: "flex", alignItems: "center", gap: 6 }}>
      <TextField value={field.text} onChange={field.setText} placeholder={String(field.rolled)}
        ariaLabel="Seed" title="A number, or any words. Blank uses the one shown." />
      <IconButton icon="dice" label="Random seed" title="Random seed" onClick={field.reroll} />
    </div>
  );
}

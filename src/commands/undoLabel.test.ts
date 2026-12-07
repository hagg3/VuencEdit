import { describe, expect, it } from "vitest";
import { undoLabel, undoWord } from "./undoLabel";

describe("undoLabel (53.5)", () => {
  it("keeps the verb before the first number or parenthesis, Title Cased", () => {
    expect(undoWord("Delete 40×40×12")).toBe("Delete");
    expect(undoWord("Paste (terrain) 8×8×4")).toBe("Paste");
    expect(undoWord("Raise (12 stamps)")).toBe("Raise");
    expect(undoWord("Pool fill (4×4)")).toBe("Pool Fill");
    expect(undoWord("Generate trees (9×9)")).toBe("Generate Trees");
    expect(undoWord("Scatter paste ×5")).toBe("Scatter Paste");
    expect(undoWord("Fill 123 blocks")).toBe("Fill");
    expect(undoWord("Extrude z+ ×3")).toBe("Extrude Z+");
  });
  it("falls back to the bare verb when there is nothing to name", () => {
    expect(undoLabel("Undo", "")).toBe("Undo");
    expect(undoLabel("Redo", "12 stamps")).toBe("Redo");
    expect(undoLabel("Redo", "Fill 9 blocks")).toBe("Redo Fill");
  });
});

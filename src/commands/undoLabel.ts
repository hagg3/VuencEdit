/**
 * 53.5: "Undo Paste" / "Redo Fill". The backend's `UndoEntry.operation` is a toast sentence with its
 * numbers in ("Delete 40×40×12", "Raise (12 stamps)", "Paste (terrain) 8×8×4"), so the menu word is
 * everything before the first number or parenthesis, in Title Case. Pure: node-testable.
 */
export function undoWord(operation: string): string {
  const cut = operation.search(/[\d×(]/);
  const head = (cut < 0 ? operation : operation.slice(0, cut)).trim();
  return head.replace(/\b\p{L}/gu, c => c.toUpperCase());
}

/** "Undo" + the action, or just the verb when there is nothing to name (empty stack, unknown label). */
export function undoLabel(verb: "Undo" | "Redo", operation: string): string {
  const w = undoWord(operation);
  return w ? `${verb} ${w}` : verb;
}

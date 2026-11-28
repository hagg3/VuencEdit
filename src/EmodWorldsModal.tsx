import Dialog, { DialogButton } from "./ui/Dialog";
import EmodWorldList from "./EmodWorldList";

/** App-menu "Eden CE Worlds…" (37.10): the same list the splash shows, for use with a world open.
 *  `onOpenWorld` is App's `openFileAt`, which runs the unsaved-changes guard. */
export default function EmodWorldsModal({ onClose, onOpenWorld }: {
  onClose: () => void;
  onOpenWorld: (path: string) => void;
}) {
  return (
    <Dialog
      size="md" icon="world" title="Eden CE Worlds" onClose={onClose}
      footer={<DialogButton onClick={onClose}>Close</DialogButton>}
    >
      <div style={{ height: "100%", display: "flex", flexDirection: "column" }}>
        <EmodWorldList onOpen={(p) => { onClose(); onOpenWorld(p); }} />
      </div>
    </Dialog>
  );
}

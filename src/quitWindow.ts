/** 37.P5a: the last step of App's `requestQuit`. Destroying the last window makes Tauri raise
 *  `ExitRequested { code: None }`, which the Rust quit guard (34.9) holds while armed — and it
 *  would hand `quit-requested` to a frontend that's already gone, leaving the process (and the
 *  world temp) alive. So disarm first; if the destroy then fails, re-arm so ⌘Q still routes
 *  through the unsaved-changes sheet. Injected deps keep it testable. */
export async function destroyWindowAndQuit(
  win: { destroy: () => Promise<void> },
  setGuard: (armed: boolean) => Promise<unknown>,
): Promise<void> {
  await setGuard(false).catch(() => {});
  try {
    await win.destroy();
  } catch (e) {
    await setGuard(true).catch(() => {});
    throw e;
  }
}

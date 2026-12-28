// Loads the page again when a part of it does not arrive. A connection within the computer can break
// or hang, and then the start picture would stay for good. The window of Mirk Studio does this itself.
(() => {
  if (window.__MIRK_DESKTOP__) return;
  const KEY = "mirk_start_tries";
  const TRIES = 5;
  let tries = 0;
  try { tries = Number(sessionStorage.getItem(KEY)) || 0; } catch { return; }

  const again = () => {
    if (tries >= TRIES) return;
    sessionStorage.setItem(KEY, String(tries + 1));
    location.reload();
  };
  // What is lost later is not part of the start, and by then the person may have typed something.
  const runs = () => window.__MIRK_RUNS_SINCE__ !== undefined;
  const isUnderWay = () => !runs() || performance.now() - window.__MIRK_RUNS_SINCE__ < 2000;
  const hasStyles = () => document.querySelector("link[rel=stylesheet]")?.sheet;

  addEventListener("error", (event) => {
    const file = event.target;
    const isPart = file instanceof HTMLScriptElement || (file instanceof HTMLLinkElement && file.rel === "stylesheet");
    if (isPart && isUnderWay()) setTimeout(again, 500);
  }, true);
  // Longer each time: a busy computer can be slow for good reasons.
  setTimeout(() => {
    if (runs() && hasStyles()) sessionStorage.removeItem(KEY);
    else again();
  }, 8000 * 2 ** tries);
})();

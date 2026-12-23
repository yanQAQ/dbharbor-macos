/** 结果挂载后立即动滚动条。轮询或多等一帧会漏掉首屏空白、滚动位置被重置的问题。 */
export function nextLargeGrid(pane: HTMLElement): Promise<HTMLElement> {
  const previous = pane.querySelector('[role="grid"]');
  return new Promise((resolve, reject) => {
    const observer = new MutationObserver(() => {
      const grid = pane.querySelector<HTMLElement>('[role="grid"][data-rows="100000"]');
      if (!grid || grid === previous) return;
      observer.disconnect();
      clearTimeout(timeout);
      resolve(grid);
    });
    const timeout = setTimeout(() => {
      observer.disconnect();
      reject(new Error("等待十万行结果超时"));
    }, 180000);
    observer.observe(pane, { childList: true, subtree: true });
  });
}

/** 递归 CTE 从 1 开始，行号和第一列都应当等于目标位置的序号。 */
async function jump(grid: HTMLElement, fraction: number) {
  const start = performance.now();
  const elapsed = () => Math.round(performance.now() - start);
  const height = grid.clientHeight;
  const content = grid.scrollHeight;
  const top = Math.round((content - height) * fraction);
  const header = grid.querySelector('[role="row"]')!.getBoundingClientRect().height;
  const rowHeight = (content - header) / 100000;
  const target = Math.floor((top + (height - header) / 2) / rowHeight) + 1;
  const find = () => grid.querySelector(`[aria-rowindex="${target + 1}"]`);
  const matches = () => {
    const row = find();
    return (
      row?.querySelector('[role="rowheader"]')?.textContent === String(target) &&
      row.querySelector('[role="gridcell"]')?.textContent === String(target)
    );
  };
  let event: number | null = null;
  let ready: number | null = matches() ? 0 : null;
  const onScroll = () => {
    event ??= elapsed();
  };
  grid.addEventListener("scroll", onScroll, { capture: true, once: true });
  const observer = new MutationObserver(() => {
    if (ready === null && matches()) ready = elapsed();
  });
  observer.observe(grid, { childList: true, subtree: true, attributeFilter: ["aria-rowindex"] });
  grid.scrollTop = top;
  const assigned = elapsed();
  let firstFrame = 0;
  let firstReady = false;
  let frame = 0;
  let timeout = 0;
  const abort = new AbortController();
  try {
    await new Promise<void>((resolve, reject) => {
      // WKWebView 被遮挡时可能只运行定时器，停止派发动画帧。
      const checkVisibility = () => {
        if (document.hidden) reject(new Error("网格滚动期间窗口不可见，计时中断"));
      };
      document.addEventListener("visibilitychange", checkVisibility, { signal: abort.signal });
      checkVisibility();
      timeout = window.setTimeout(() => {
        reject(
          new Error(
            `网格滚动等待动画帧超时 ${JSON.stringify({ fraction, assigned, event, ready, firstFrame, visibility: document.visibilityState })}`,
          ),
        );
      }, 3000);
      frame = requestAnimationFrame(() => {
        firstFrame = elapsed();
        firstReady = matches();
        frame = requestAnimationFrame(() => resolve());
      });
    });
  } finally {
    abort.abort();
    clearTimeout(timeout);
    cancelAnimationFrame(frame);
    observer.disconnect();
    grid.removeEventListener("scroll", onScroll, true);
  }
  const total = elapsed();
  const rect = grid.getBoundingClientRect();
  const box = find()?.getBoundingClientRect();
  const valid =
    Math.abs(grid.scrollTop - top) <= 1 &&
    !!box &&
    box.top >= rect.top + header &&
    box.bottom <= rect.top + height &&
    matches();
  return { fraction, assigned, event, ready, firstFrame, firstReady, total, target, valid };
}

export async function scrollLargeGrid(grid: HTMLElement) {
  const rendered = grid.querySelectorAll('[role="row"]').length;
  const steps = [];
  for (const fraction of [0.1, 0.3, 0.5, 0.7, 0.9, 0.5, 0.2, 1]) {
    steps.push(await jump(grid, fraction));
  }
  const lastNumber = Array.from(grid.querySelectorAll('[role="rowheader"]')).at(-1)?.textContent;
  const worst = Math.max(...steps.map((step) => step.total));
  const first = steps[0]!;
  const ok =
    rendered > 1 &&
    rendered < 120 &&
    lastNumber === "100000" &&
    steps.every((step) => step.firstReady && step.valid && step.total < 250);
  return { ok, rendered, first, worst, lastNumber, steps };
}

/** 末行被选中后测试小幅滚动、滚出视口、再滚回来。选区不能跟着复用的节点走。 */
export async function verifyGridSelection(grid: HTMLElement): Promise<boolean> {
  const selected = () => grid.querySelector('[role="gridcell"][aria-selected="true"]')?.textContent;
  const cell = grid.querySelector<HTMLElement>('[aria-rowindex="100001"] [role="gridcell"]');
  if (!cell) return false;
  cell.click();
  await Promise.resolve();
  const near = await jump(grid, 0.99999);
  if (!near.valid || selected() !== "100000") return false;
  const away = await jump(grid, 0.5);
  if (!away.valid || selected() !== undefined) return false;
  const back = await jump(grid, 1);
  return back.valid && selected() === "100000";
}

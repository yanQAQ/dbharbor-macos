/**
 * 全局嵌套模态框栈（LIFO）：
 * - 按下 Escape 时只关闭最顶层的弹窗，避免连带关掉下层对话框；
 * - 供全局快捷键判断当前是否存在打开中的模态框。
 */
const stack: symbol[] = [];

export function pushModal(token: symbol): void {
  stack.push(token);
}

export function popModal(token: symbol): void {
  const idx = stack.lastIndexOf(token);
  if (idx >= 0) stack.splice(idx, 1);
}

export function isTopModal(token: symbol): boolean {
  return stack[stack.length - 1] === token;
}

export function hasOpenModal(): boolean {
  return stack.length > 0;
}

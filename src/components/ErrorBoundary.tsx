import { Component, type ErrorInfo, type ReactNode } from "react";

interface ErrorBoundaryProps {
  children: ReactNode;
  /** 变化时清除错误并重新渲染，用于切换视图后自动恢复 */
  resetKey: string;
}

interface ErrorBoundaryState {
  error: Error | null;
}

/** 单个视图渲染崩溃时只替换该视图，不拖垮整个窗口。 */
export class ErrorBoundary extends Component<ErrorBoundaryProps, ErrorBoundaryState> {
  override state: ErrorBoundaryState = { error: null };

  static getDerivedStateFromError(error: unknown): ErrorBoundaryState {
    return { error: error instanceof Error ? error : new Error(String(error)) };
  }

  override componentDidCatch(error: Error, info: ErrorInfo): void {
    console.error("[DBHarbor] 视图渲染失败", error, info.componentStack);
  }

  override componentDidUpdate(prevProps: ErrorBoundaryProps): void {
    if (prevProps.resetKey !== this.props.resetKey && this.state.error) {
      this.setState({ error: null });
    }
  }

  override render(): ReactNode {
    if (!this.state.error) return this.props.children;

    return (
      <div className="flex h-full flex-col items-center justify-center gap-4 px-10 text-center">
        <h1 className="text-lg font-semibold">这个视图出了问题</h1>
        <pre className="max-w-lg overflow-auto rounded-lg bg-neutral-100 p-3 text-left font-mono text-xs text-red-700 dark:bg-neutral-900 dark:text-red-400">
          {this.state.error.message}
        </pre>
        <button
          type="button"
          onClick={() => this.setState({ error: null })}
          className="h-8 rounded-lg bg-brand px-3 text-[13px] font-medium text-white hover:bg-brand-hover"
        >
          重试
        </button>
      </div>
    );
  }
}

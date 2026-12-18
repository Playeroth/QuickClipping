import React from "react";
import ReactDOM from "react-dom/client";
import "./index.css";
import { App } from "./App";
import { cx, ui } from "./styles/ui";

class RootErrorBoundary extends React.Component<
  { children: React.ReactNode },
  { error: Error | null }
> {
  state: { error: Error | null } = { error: null };

  static getDerivedStateFromError(error: Error) {
    return { error };
  }

  render() {
    if (this.state.error) {
      return (
        <div className="flex h-screen w-screen flex-col items-center justify-center gap-3 bg-zinc-950 p-6 text-center text-zinc-200">
          <div className="text-sm font-semibold text-red-400">UI hit an unexpected error</div>
          <div className="max-w-md text-xs text-zinc-400">{this.state.error.message}</div>
          <button
            onClick={() => window.location.reload()}
            className={cx(ui.button.primary, "px-4 py-1.5 text-xs font-medium")}
          >
            Reload App
          </button>
        </div>
      );
    }
    return this.props.children;
  }
}

ReactDOM.createRoot(document.getElementById("root")!).render(
  <React.StrictMode>
    <RootErrorBoundary>
      <App />
    </RootErrorBoundary>
  </React.StrictMode>
);

import React from "react";
import { createRoot } from "react-dom/client";
import { App } from "./App";
import { loader } from "@monaco-editor/react";
import * as monaco from "monaco-editor";
import "./index.css";

loader.config({ monaco });

// Marker for the CLI-side test that the embedded UI is the React build.
declare global {
  interface Window {
    __PERFSCALE_UI__?: string;
  }
}
window.__PERFSCALE_UI__ = "react";
document.documentElement.classList.add("dark");

createRoot(document.getElementById("root")!).render(
  <React.StrictMode>
    <App />
  </React.StrictMode>,
);

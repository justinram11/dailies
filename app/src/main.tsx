import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
// Tokens and base rules first, so component CSS (imported by the components) wins ties.
import "./styles.css";
import { App } from "./App";

const root = document.getElementById("root");
if (!root) throw new Error("missing #root");
createRoot(root).render(
  <StrictMode>
    <App />
  </StrictMode>,
);

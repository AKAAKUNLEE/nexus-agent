import { createRoot } from "react-dom/client";
import { App } from "./App";
import { startPolling } from "./store";
import "./styles.css";

const root = document.getElementById("root");
if (root) {
  createRoot(root).render(<App />);
  startPolling();
}

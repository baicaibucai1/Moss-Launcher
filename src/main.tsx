import { createRoot } from "react-dom/client";
import App from "./App";
import "./styles.css";
import "./postcards.css";
import "./accounts.css";
import "./appearance.css";
import "./workspace.css";
import { initializeAppearance } from "./lib/appearance";

const root = document.getElementById("root");

if (!root) {
  throw new Error("Root element not found");
}

initializeAppearance();
createRoot(root).render(<App />);

import "@mantine/core/styles.css";
import "@mantine/notifications/styles.css";
import "./global.css";

import { MantineProvider, localStorageColorSchemeManager } from "@mantine/core";
import { Notifications } from "@mantine/notifications";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { App } from "./App";
import { theme } from "./theme";

// The push handler lives in the service worker; registering it is safe
// everywhere and required before `pushManager.subscribe`.
if ("serviceWorker" in navigator && window.isSecureContext) {
  window.addEventListener("load", () => {
    navigator.serviceWorker.register("/sw.js").catch(() => {
      // No worker (private mode, unsupported browser): the dashboard works,
      // the Notifications page says so.
    });
  });
}

const colorScheme = localStorageColorSchemeManager({ key: "llm-router.scheme" });
const root = document.getElementById("root");
if (!root) throw new Error("index.html has no #root element");

createRoot(root).render(
  <StrictMode>
    <MantineProvider theme={theme} defaultColorScheme="dark" colorSchemeManager={colorScheme}>
      <Notifications position="bottom-right" limit={3} autoClose={4000} />
      <App />
    </MantineProvider>
  </StrictMode>,
);
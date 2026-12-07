// Web Push handler: one visible notification per push, then a click opens
// the page the alert is about. Safari penalizes a push that shows nothing,
// so a broken payload still becomes a notification.

self.addEventListener("push", (event) => {
  let payload = { title: "llm-router", body: "", topic: undefined, url: "#/overview" };
  try {
    const parsed = event.data ? event.data.json() : null;
    if (parsed && typeof parsed === "object") payload = { ...payload, ...parsed };
    else if (event.data) payload.body = event.data.text();
  } catch {
    if (event.data) payload.body = event.data.text();
  }
  event.waitUntil(
    self.registration.showNotification(payload.title, {
      body: payload.body,
      // The tag is the meter id: a newer alert replaces the older one of
      // the same meter instead of piling up.
      tag: payload.topic || "llm-router",
      // A newer alert for the same meter replaces the older one loudly.
      renotify: true,
      data: { url: payload.url || "#/overview" },
    }),
  );
});

self.addEventListener("notificationclick", (event) => {
  event.notification.close();
  const url = new URL(event.notification.data?.url || "#/overview", self.location.origin).href;
  event.waitUntil(
    (async () => {
      const windows = await self.clients.matchAll({ type: "window", includeUncontrolled: true });
      for (const client of windows) {
        if ("focus" in client) {
          await client.focus();
          client.navigate(url);
          return;
        }
      }
      await self.clients.openWindow(url);
    })(),
  );
});

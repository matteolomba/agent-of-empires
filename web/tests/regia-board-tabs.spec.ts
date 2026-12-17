// The regia board keeps its tab, project filter and archive window in the
// URL. This spec pins the round trip from the URL, the tablist keyboard
// behaviour and the focus hand-off to the panel.

import { test, expect } from "./helpers/mockedTest";

const board = {
  colonne: {
    pianificato: [
      {
        change: "uno",
        progetto: "alpha",
        path: "/a/openspec/changes/uno",
        stato: "in corso",
        fetta: "1.1",
        sessioni: [],
        stato_sessioni: [],
        bloccata: false,
        mappa: "non avviato",
      },
    ],
    "in corso": [],
    bloccato: [],
    fatto: [
      {
        change: "due",
        progetto: "alpha",
        stato: "in corso",
        fetta: "1.1",
        sessioni: [],
        stato_sessioni: [],
        bloccata: false,
        mappa: "non avviato",
      },
    ],
  },
  fonti: {},
  completo: true,
  sessioni_senza_piano: 0,
  totali: 1,
  fonti_silenziose: [],
  registro: { schema: 1, voci: [] },
  archiviate: {
    voci: [{ data: "2026-12-17", progetto: "alpha", change: "vecchia", giorni: 0, path: "/a/vecchia" }],
    totale: 1,
    oggi: 1,
    settimana: 1,
    mese: 1,
    serie: [{ data: "2026-12-16", n: 1 }],
  },
  stato: { spostamenti: {}, storia: [] },
  knowledge: {
    items: [
      {
        id: "k1",
        titolo: "Knowledge uno",
        progetto: "alpha",
        stato: "aperto",
        categoria: "issue",
        testo_breve: "prima voce",
      },
    ],
    aggiornato_il: "2026-12-17",
  },
};

const approvazioni = { proposte: [], voci: [], storia: [], snapshot: {}, rifiutate: [] };

test.beforeEach(async ({ page }) => {
  await page.route("**/api/board*", (r) => r.fulfill({ json: board }));
  await page.route("**/api/progetti", (r) =>
    r.fulfill({ json: { progetti: [{ nome: "alpha", path: "/a", piani: 1, per_stato: {} }] } }),
  );
  await page.route("**/api/regia/approvazioni", (r) => r.fulfill({ json: approvazioni }));
  await page.route("**/api/regia/scan*", (r) => r.fulfill({ json: { segnalazioni: [] } }));
  // The board stream stays open; a closed body only makes the client retry.
  await page.route("**/api/regia/board/stream", (r) =>
    r.fulfill({ status: 200, contentType: "text/event-stream", body: "" }),
  );
});

test("restores tab, project filter and archive window from the URL", async ({ page }) => {
  await page.goto("/board?tab=archive&progetto=alpha&arch=oggi");

  const archiveTab = page.getByRole("tab", { name: /Archive/ });
  await expect(archiveTab).toHaveAttribute("aria-selected", "true");
  await expect(page.getByLabel("Filter by project")).toHaveValue("alpha");
  await expect(page.getByText(/Archived changes.*\(1\)/)).toBeVisible();

  await page.reload();
  await expect(archiveTab).toHaveAttribute("aria-selected", "true");
  await expect(page.getByLabel("Filter by project")).toHaveValue("alpha");

  await page.getByRole("tab", { name: /Board/ }).click();
  await page.goBack();
  await expect(archiveTab).toHaveAttribute("aria-selected", "true");
  await page.goForward();
  await expect(page.getByRole("tab", { name: /Board/ })).toHaveAttribute("aria-selected", "true");
});

test("activating a tab updates the URL and moves focus to the panel", async ({ page }) => {
  await page.goto("/board");

  await page.getByRole("tab", { name: /Knowledge/ }).click();

  await expect(page).toHaveURL(/tab=knowledge/);
  await expect(page.getByRole("tabpanel")).toBeFocused();
  await expect(page.getByText("Knowledge uno")).toBeVisible();
});

test("opens the change link with Enter", async ({ page }) => {
  await page.route("**/api/regia/change-file*", (r) => r.fulfill({ contentType: "text/html", body: "<p>plan</p>" }));
  await page.goto("/board");

  const link = page.getByRole("link", { name: "uno" });
  await link.focus();
  await page.keyboard.press("Enter");

  await expect(page.getByTitle("Plan of uno")).toBeVisible();
  await expect(page).toHaveURL(/\/board/);
});

test("moves a card with the keyboard and undoes it", async ({ page }) => {
  // The move gives the server a history to undo, so the reloaded board
  // enables the Undo button the test then clicks.
  let storia: unknown[] = [];
  await page.route("**/api/board*", (r) => r.fulfill({ json: { ...board, stato: { spostamenti: {}, storia } } }));
  await page.route("**/api/regia/board/move", (r) => {
    storia = [{ chiave: "alpha\u0000uno", colonna: "pianificato" }];
    return r.fulfill({
      json: {
        esito: "spostato",
        change: "uno",
        colonna: "in corso",
        stato: { spostamenti: {}, storia },
      },
    });
  });
  await page.route("**/api/regia/board/undo", (r) =>
    r.fulfill({ json: { esito: "annullato", stato: { spostamenti: {}, storia: [] } } }),
  );
  await page.goto("/board");

  const request = page.waitForRequest((req) => req.url().includes("/api/regia/board/move"));
  const handle = page.getByRole("button", { name: "Move uno" });
  await handle.focus();
  await page.keyboard.press("Space");

  // The live region is written as the sensor moves, so it is the immediate
  // signal of the target: keep moving right until it names a column.
  const live = () => page.locator("[aria-live]").allTextContents();
  await expect
    .poll(
      async () => {
        await page.keyboard.press("ArrowRight");
        return (await live()).join(" ");
      },
      { timeout: 10000 },
    )
    .toMatch(/Over (in corso|bloccato|fatto)\./);
  const testo = (await live()).join(" ");
  const colonna = ["in corso", "bloccato", "fatto"].find((nome) => testo.includes(`Over ${nome}.`))!;

  await page.keyboard.press("Space");

  expect((await request).postDataJSON()).toEqual({
    change: "uno",
    colonna,
    progetto: "alpha",
  });

  const undo = page.waitForRequest((req) => req.url().includes("/api/regia/board/undo"));
  await page.getByRole("button", { name: "Undo" }).click();
  await undo;
});

test("queues an action and links the session it names", async ({ page }) => {
  await page.route("**/api/regia/azioni", (r) =>
    r.fulfill({
      json: {
        id: "s1|uno",
        sessione: "s1",
        progetto: "alpha",
        change: "uno",
        fetta: "1.1",
        titolo: "Uno",
        testo: "prompt",
        stato: "approvata",
        approvata_il: "2026-12-17",
        tentativi: 0,
        ultimo_esito: "",
      },
    }),
  );
  await page.goto("/board");

  await page.getByRole("button", { name: "Miglioramenti" }).first().click();

  await expect(page.getByRole("status").filter({ hasText: "accodata" })).toContainText(
    "miglioramenti accodata per uno",
  );
  await expect(page.getByRole("link", { name: "Open session" })).toHaveAttribute("href", "/session/s1");
});

test("opens the archive window from a count and keeps it in the URL", async ({ page }) => {
  await page.goto("/board?tab=archive");

  await page.getByRole("button", { name: /7 days/ }).click();
  await expect(page).toHaveURL(/arch=settimana/);
  await expect(page.getByText(/Archived changes.*\(1\)/)).toBeVisible();
  await expect(page.getByRole("button", { name: /7 days/ })).toHaveAttribute("aria-pressed", "true");

  await page.getByRole("button", { name: "Close" }).click();
  await expect(page).not.toHaveURL(/arch=/);
});

test("says when a section is empty or its source fails", async ({ page }) => {
  await page.route("**/api/board*", (r) =>
    r.fulfill({ json: { ...board, knowledge: { items: [], aggiornato_il: "2026-12-17" } } }),
  );
  await page.goto("/board?tab=knowledge");
  await expect(page.getByText("No open knowledge items.")).toBeVisible();

  await page.route("**/api/board*", (r) =>
    r.fulfill({ json: { ...board, knowledge: { items: [], errore: "gateway giù" } } }),
  );
  await page.reload();
  await expect(page.getByText("Knowledge source unavailable: gateway giù")).toBeVisible();
});

test("links only the queue entries with a real session", async ({ page }) => {
  const voce = {
    progetto: "alpha",
    fetta: "1.1",
    titolo: "Uno",
    testo: "prompt",
    stato: "approvata",
    approvata_il: "2026-12-17",
    tentativi: 0,
    ultimo_esito: "",
  };
  await page.route("**/api/regia/approvazioni", (r) =>
    r.fulfill({
      json: {
        proposte: [],
        voci: [
          { ...voce, id: "s1|uno", sessione: "s1", change: "uno" },
          { ...voce, id: "web|due", sessione: "web", change: "due" },
        ],
        storia: [],
        snapshot: {},
        rifiutate: [],
      },
    }),
  );
  await page.goto("/board?tab=queue");

  const link = page.getByRole("link", { name: "Open session" });
  await expect(link).toHaveCount(1);
  await expect(link).toHaveAttribute("href", "/session/s1");
});

test("shows the empty queue and the error of a failed refresh", async ({ page }) => {
  await page.goto("/board?tab=queue");
  await expect(page.getByText("No approved action waiting.")).toBeVisible();

  await page.route("**/api/regia/approvazioni", (r) => r.fulfill({ status: 500, body: "" }));
  await page.getByRole("button", { name: "Refresh queue" }).click();

  await expect(page.getByText("The dispatch queue could not be loaded.")).toBeVisible();
  await expect(page.getByRole("button", { name: "Retry" })).toBeVisible();
});

test("keeps the configuration scan compact until it is opened", async ({ page }) => {
  await page.route("**/api/regia/scan*", (r) =>
    r.fulfill({
      json: {
        segnalazioni: [{ percorso: "/p/.env", chiave: "API_KEY", tipo_problema: "segreto_sospetto" }],
      },
    }),
  );
  await page.goto("/board");

  await expect(page.getByText("1 suspicious key")).toBeVisible();
  await expect(page.getByRole("table")).toHaveCount(0);
  await page.getByRole("button", { name: "Configuration scan" }).click();
  await expect(page.getByRole("table")).toBeVisible();
});

test("shows one status at a time on a phone", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto("/board");

  await expect(page.getByText("uno", { exact: true })).toBeVisible();
  await expect(page.getByText("due", { exact: true })).toBeHidden();

  await page.getByRole("button", { name: /^Fatto/ }).click();
  await expect(page.getByText("due", { exact: true })).toBeVisible();
  await expect(page.getByText("uno", { exact: true })).toBeHidden();
});

test("says when nothing is archived", async ({ page }) => {
  await page.route("**/api/board*", (r) =>
    r.fulfill({
      json: { ...board, archiviate: { voci: [], totale: 0, oggi: 0, settimana: 0, mese: 0, serie: [] } },
    }),
  );
  await page.goto("/board?tab=archive");

  await expect(page.getByText("No archived change yet.")).toBeVisible();
});

test("arrow keys move between tabs and follow the URL", async ({ page }) => {
  await page.goto("/board");

  await page.getByRole("tab", { name: /Board/ }).focus();
  await page.keyboard.press("ArrowRight");

  await expect(page.getByRole("tab", { name: /Knowledge/ })).toBeFocused();
  await expect(page).toHaveURL(/tab=knowledge/);
});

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
    fatto: [],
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

  await page.getByRole("button", { name: "Miglioramenti" }).click();

  await expect(page.getByRole("status").filter({ hasText: "accodata" })).toContainText(
    "miglioramenti accodata per uno",
  );
  await expect(page.getByRole("link", { name: "Open session" })).toHaveAttribute("href", "/session/s1");
});

test("arrow keys move between tabs and follow the URL", async ({ page }) => {
  await page.goto("/board");

  await page.getByRole("tab", { name: /Board/ }).focus();
  await page.keyboard.press("ArrowRight");

  await expect(page.getByRole("tab", { name: /Knowledge/ })).toBeFocused();
  await expect(page).toHaveURL(/tab=knowledge/);
});

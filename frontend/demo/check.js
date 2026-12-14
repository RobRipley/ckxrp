async (page) => {
  const origin = "http://127.0.0.1:5186";
  const errors = [];
  const unexpectedRequests = [];
  const check = (condition, message) => { if (!condition) throw new Error(message); };
  page.on("pageerror", (error) => errors.push(error.message));
  page.on("console", (message) => {
    if (message.type() === "error") errors.push(message.text());
  });
  await page.route("**/*", (route) => {
    const url = route.request().url();
    if (new URL(url).origin === origin) return route.continue();
    unexpectedRequests.push(url);
    return route.abort();
  });
  await page.setViewportSize({ width: 1220, height: 1000 });
  await page.goto(origin, { waitUntil: "domcontentloaded" });
  await page.clock.install({ time: new Date("2026-12-14T02:46:10Z") });
  await page.clock.pauseAt(new Date("2026-12-14T02:46:15Z"));
  await page.getByText("Simulated offline fixture", { exact: true }).waitFor();
  await page.getByText("Your ckXRP balance", { exact: true }).waitFor();
  check((await page.title()) === "ckXRP offline demo fixture", "Wrong page");

  const input = page.getByRole("textbox", { name: "3 — Deposit transaction hash" });
  const recheck = page.getByRole("button", { name: "Recheck deposit", exact: true });
  const calls = () => page.evaluate(() => window.ckxrpFixture.depositCalls);
  const hash = await page.evaluate(() => window.ckxrpFixture.hash);
  await page.getByRole("button", { name: "Use fixture hash" }).click();
  check(await input.inputValue() === hash, "Fixture hash was not entered");
  await page.getByRole("button", { name: "Check deposit", exact: true }).click();
  await page.getByText("Deposit pending. Checking the same transaction again in about 15 seconds.").waitFor();
  await page.clock.runFor(14_999);
  check((await calls()).length === 1, "Check before the 15-second interval");
  await page.clock.runFor(1);
  for (let tick = 0; tick < 7; tick++) await page.clock.runFor(15_000);
  await page.getByText("Deposit still pending. Automatic checks paused.").waitFor();
  const automatic = await calls();
  check(automatic.length === 9, "Automatic loop must stop at nine calls");
  check(automatic.every((call, index) => index === 0 || call.at - automatic[index - 1].at >= 15_000),
    "Automatic checks were closer than 15 seconds");
  const maxInMinute = Math.max(...automatic.map(({ at }) =>
    automatic.filter((call) => call.at >= at && call.at < at + 60_000).length));
  check(maxInMinute === 4, "Automatic loop exceeded its four-check minute budget");
  check(await recheck.isDisabled(), "Manual recheck bypassed the cooldown");
  await page.clock.runFor(15_000);
  check((await calls()).length === 9, "Automatic loop continued while paused");

  await page.getByLabel("Deposit response").selectOption("recover");
  await recheck.click();
  await page.clock.runFor(15_000);
  await page.getByText("The deposit check did not return a result.").waitFor();
  await page.getByText(/Recheck the same transaction hash. Do not send XRP again./).waitFor();
  check(await input.inputValue() === hash, "Lost reply changed the saved hash");
  await page.clock.runFor(15_000);
  await recheck.click();
  await page.getByText("Credited 8 ckXRP.", { exact: true }).waitFor();
  check((await calls()).length === 12 && (await calls()).every((call) => call.hash === hash),
    "Recovery did not recheck only the original hash");
  check((await page.locator(".readout .whole").innerText()) === "8", "Recovery did not refresh balance");

  await page.clock.runFor(15_000);
  await page.getByLabel("Deposit response").selectOption("rejected");
  await page.getByRole("button", { name: "Check deposit", exact: true }).click();
  await page.getByText("The minter could not complete the deposit check.").waitFor();
  check(await input.inputValue() === hash, "Minter error changed the saved hash");
  await page.clock.runFor(15_000);
  await page.getByLabel("Deposit response").selectOption("pending");
  await recheck.click();
  await page.getByText("Deposit pending. Checking the same transaction again in about 15 seconds.").waitFor();
  await page.getByRole("button", { name: "Burn → Withdraw", exact: true }).click();
  await page.clock.runFor(30_000);
  check((await calls()).length === 14, "Switching views left a timer running");
  await page.getByRole("button", { name: "Deposit → Mint", exact: true }).click();
  check(await input.inputValue() === hash, "Switching views discarded the saved hash");

  const reserve = page.locator(".reserve");
  const row = (name) => reserve.locator(".reserve-grid > div")
    .filter({ has: page.getByText(name, { exact: true }) }).locator("dd");
  const expectRow = async (name, expected) => {
    const value = await row(name).innerText();
    check(value.split("\n").includes(expected), `${name}: expected ${expected}; saw ${value}`);
  };
  const status = (label) => reserve.locator("summary").getByText(label, { exact: true });
  const refresh = async (scenario, label) => {
    await page.getByLabel("Reserve response").selectOption(scenario);
    await reserve.getByRole("button", { name: "Refresh snapshot" }).click();
    await status(label).waitFor();
  };

  await reserve.locator("summary").click();
  await status("Observed").waitFor();
  await expectRow("Custody verification mode", "Paired XRPL sources");
  await expectRow("Custody read observed", "2026-12-14 02:45:00 UTC");
  await expectRow("Validated XRPL ledger", "470,474");
  await expectRow("Validated XRPL ledger", "First seen 2026-12-14 02:44:30 UTC");
  await expectRow("Custody XRP balance", "12.75 XRP");
  await expectRow("Total reserve obligations", "12.75 XRP");
  await expectRow("ckXRP ledger supply", "10.125 ckXRP");
  await expectRow("Operator reserve", "1.25 XRP");
  await expectRow("Quarantined deposits", "0.5 XRP");
  await expectRow("Withdrawals still owed", "0.875 XRP");
  await expectRow("Recorded verdict", "Within tolerance");

  await page.setViewportSize({ width: 390, height: 844 });
  await refresh("short", "Shortfall");
  await expectRow("Custody verification mode", "Single XRPL source");
  await expectRow("Minter halt status", "Halted");
  await expectRow("Custody XRP balance", "12.25 XRP");
  await expectRow("Total reserve obligations", "12.75 XRP");
  await expectRow("Recorded verdict", "0.5 XRP shortfall");
  check(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), "Mobile layout overflow");
  await page.clock.runFor(60_001);
  await status("Refresh needed").waitFor();
  await expectRow("Minter halt status", "Last reported halted");
  await refresh("disputed", "Disputed");
  await reserve.getByRole("heading", { name: "Historical observation" }).waitFor();
  await expectRow("Minter halt status", "No halt reported");
  await expectRow("Latest reconciliation attempt", "2026-12-14 02:46:01 UTC");
  await expectRow("Custody read observed", "2026-12-14 02:45:00 UTC");
  await expectRow("Recorded verdict", "0.5 XRP shortfall");
  await refresh("stale", "Stale");
  await reserve.getByRole("heading", { name: "Historical observation" }).waitFor();
  await refresh("unavailable", "Unavailable");
  await reserve.getByRole("heading", { name: "Historical observation" }).waitFor();
  await refresh("transport", "Query unavailable");
  await reserve.getByRole("heading", { name: "Historical observation" }).waitFor();
  await refresh("empty", "No snapshot");
  check(await row("Custody XRP balance").count() === 0, "Empty snapshot retained an amount");
  await refresh("older", "Unsupported");
  check(await row("Custody XRP balance").count() === 0, "Older interface reported a balance");

  const reserveCalls = await page.evaluate(() => window.ckxrpFixture.reserveCalls);
  check(reserveCalls.length === 8 && reserveCalls.every((call) => call.methodName === "get_reserve_snapshot"),
    "Reserve display issued a call outside the snapshot contract");
  check(await page.locator("vite-error-overlay").count() === 0, "Vite error overlay found");
  check(errors.length === 0 && unexpectedRequests.length === 0, JSON.stringify({ errors, unexpectedRequests }));
  return { viewports: ["1220x1000", "390x844"], automaticChecks: automatic.length, maxInMinute,
    recoveryHash: hash, reserveScenarios: reserveCalls.map((call) => call.scenario), obligations: "12.75 XRP" };
}

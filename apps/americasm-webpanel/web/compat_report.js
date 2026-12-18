"use strict";
(function () {
  const byId = id => document.getElementById(id);
  if (!byId("compat-report-file")) return;

  const maxReportBytes = 5 * 1024 * 1024;
  const compatReportStatuses = {
    works: { label: "Statically mapped (works)", badge: "badge-ok" },
    partly: { label: "Partly mapped", badge: "badge-warn" },
    missing: { label: "Missing", badge: "badge-danger" },
  };

  function validateCompatibilityReport(report) {
    if (!report || report.version !== 1 || !Array.isArray(report.resources)) {
      throw new Error("Expected a version 1 compatibility report with a resources array.");
    }
    const isStringArray = value => Array.isArray(value) && value.every(item => typeof item === "string");
    for (const [index, resource] of report.resources.entries()) {
      if (!resource || typeof resource.name !== "string" ||
          typeof resource.status !== "string" || !Object.hasOwn(compatReportStatuses, resource.status) ||
          !isStringArray(resource.missing) || !isStringArray(resource.notes)) {
        throw new Error("Invalid resource entry " + (index + 1) + ".");
      }
    }
    return report.resources;
  }

  function renderCompatibilityReport(resources) {
    const body = byId("compat-report-body");
    const rows = resources.map(resource => {
      const row = document.createElement("tr");
      row.insertCell().textContent = resource.name;
      const status = compatReportStatuses[resource.status];
      const badge = document.createElement("span");
      badge.className = "badge " + status.badge;
      badge.textContent = status.label;
      row.insertCell().append(badge);
      for (const values of [resource.missing, resource.notes]) {
        const cell = row.insertCell();
        cell.textContent = values.length ? values.join("\n") : "—";
      }
      return row;
    });
    body.replaceChildren(...rows);
    byId("compat-report-results").classList.toggle("hidden", resources.length === 0);
    byId("compat-report-status").textContent = resources.length + " resources in report.";
  }

  let compatReportSelection = 0;
  window.addEventListener("americasm:import-report", event => {
    // Any local selection (including a cleared picker) takes priority for this page lifetime.
    if (compatReportSelection !== 0) return;
    const result = event.detail;
    byId("compat-report-body").replaceChildren();
    byId("compat-report-results").classList.add("hidden");
    byId("compat-report-error").classList.add("hidden");
    if (result.reset || (result.ok && result.data.available === false)) {
      byId("compat-report-status").textContent = "No report loaded.";
      return;
    }
    try {
      if (!result.ok) throw new Error("Could not load the server report.");
      if (new TextEncoder().encode(JSON.stringify(result.data)).byteLength > maxReportBytes) {
        throw new Error("Report exceeds the 5 MB limit.");
      }
      renderCompatibilityReport(validateCompatibilityReport(result.data));
      byId("compat-report-status").textContent += " Loaded from this server.";
    } catch (error) {
      byId("compat-report-status").textContent = "Choose a local report file.";
      byId("compat-report-error").textContent = error.message;
      byId("compat-report-error").classList.remove("hidden");
    }
  });
  byId("compat-report-file").addEventListener("change", async function () {
    const generation = ++compatReportSelection;
    const file = this.files[0];
    byId("compat-report-body").replaceChildren();
    byId("compat-report-results").classList.add("hidden");
    byId("compat-report-error").classList.add("hidden");
    byId("compat-report-status").textContent = file ? "Reading report…" : "No report loaded.";
    if (!file) return;
    try {
      // A local file may be untrusted. Bound parsing and never send its contents to the panel API.
      if (file.size > maxReportBytes) throw new Error("Report exceeds the 5 MB limit.");
      const resources = validateCompatibilityReport(JSON.parse(await file.text()));
      if (generation === compatReportSelection) renderCompatibilityReport(resources);
    } catch (error) {
      if (generation !== compatReportSelection) return;
      byId("compat-report-status").textContent = "Could not import report.";
      byId("compat-report-error").textContent =
        error instanceof SyntaxError ? "Invalid JSON report." : error.message;
      byId("compat-report-error").classList.remove("hidden");
    }
  });
})();

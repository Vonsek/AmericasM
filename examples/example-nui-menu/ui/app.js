// Strict-CSP NUI script for example-nui-menu (textContent/createElement only, verified parent origin).
(function () {
  "use strict";

  var NUI_ORIGIN = "https://americasm-nui.local";
  var overlay = document.getElementById("overlay");
  var actionList = document.getElementById("actionList");
  var closeBtn = document.getElementById("closeBtn");
  var reqCounter = 0;

  function postNui(callback, payload) {
    reqCounter += 1;
    window.parent.postMessage(
      { callback: callback, reqId: reqCounter, payload: payload || {} },
      NUI_ORIGIN
    );
  }

  function renderActions(actions) {
    while (actionList.firstChild) {
      actionList.removeChild(actionList.firstChild);
    }
    if (!Array.isArray(actions)) return;

    for (var i = 0; i < actions.length; i++) {
      (function (item) {
        var btn = document.createElement("button");
        btn.type = "button";
        btn.className = "action-btn";

        var title = document.createElement("span");
        title.className = "action-title";
        title.textContent = String(item.title || item.id || "Action");

        var detail = document.createElement("span");
        detail.className = "action-detail";
        detail.textContent = String(item.detail || "");

        btn.appendChild(title);
        btn.appendChild(detail);
        btn.addEventListener("click", function () {
          postNui("selectAction", { actionId: String(item.id || "") });
        });
        actionList.appendChild(btn);
      })(actions[i]);
    }
  }

  window.addEventListener("message", function (event) {
    if (event.source !== window.parent || event.origin !== NUI_ORIGIN) return;
    var data = event.data;
    if (!data || data.type !== "example_nui:toggle") return;
    if (data.open) {
      renderActions(data.actions);
      overlay.hidden = false;
    } else {
      overlay.hidden = true;
    }
  });

  if (closeBtn) {
    closeBtn.addEventListener("click", function () {
      overlay.hidden = true;
      postNui("close", {});
    });
  }

  document.addEventListener("keydown", function (ev) {
    if (ev.key === "Escape" && overlay && !overlay.hidden) {
      overlay.hidden = true;
      postNui("close", {});
    }
  });
})();

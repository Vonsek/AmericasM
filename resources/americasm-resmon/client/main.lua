-- Client-side `/resmon` developer telemetry overlay controller (V2 Flat Industrial HUD strip).

local overlayVisible = false
local lastSnapshot = nil
local clientTickPeakMs = 0.0
local clientTickSamples = 0
local clientTickSumMs = 0.0
local lastReportUnix = 0

local function renderResmonHud(summary)
    if type(lib) == "table" and type(lib.showTextUI) == "function" then
        lib.showTextUI(summary, { key = "RESMON" })
    elseif ShowHelpText then
        ShowHelpText(summary)
    end
end

local function hideResmonHud()
    if type(lib) == "table" and type(lib.hideTextUI) == "function" then
        lib.hideTextUI()
    end
    if ShowHelpText then
        ShowHelpText("Resmon overlay hidden.")
    end
end

RegisterNetEvent("cta:resmon:toggle", function(snap)
    overlayVisible = not overlayVisible
    if type(snap) == "table" then
        lastSnapshot = snap
    end
    if overlayVisible then
        renderResmonHud(FormatResmonSummary(lastSnapshot))
    else
        hideResmonHud()
    end
end)

RegisterNetEvent("cta:resmon:snapshot", function(snap)
    if type(snap) == "table" then
        lastSnapshot = snap
        if overlayVisible then
            renderResmonHud(FormatResmonSummary(lastSnapshot))
        end
    end
end)

OnTick(function(dtMs)
    local dt = tonumber(dtMs)
    if ResmonIsFiniteNumber(dt) and dt >= 0.0 and dt <= 10000.0 then
        clientTickSamples = clientTickSamples + 1
        clientTickSumMs = clientTickSumMs + dt
        if dt > clientTickPeakMs then
            clientTickPeakMs = dt
        end
        -- Opt-in 0.5 Hz compact client Lua telemetry report (<= 128 B) for V2.4 server resmon aggregation.
        local now = os.time()
        if now - lastReportUnix >= 2 and type(TriggerServerEvent) == "function" then
            lastReportUnix = now
            local avgUs = math.floor((clientTickSumMs / math.max(1, clientTickSamples)) * 1000.0)
            local peakUs = math.floor(clientTickPeakMs * 1000.0)
            TriggerServerEvent("resmon:client_sample", avgUs, peakUs, 0)
        end
    end
end)

exports("IsResmonVisible", function()
    return overlayVisible
end)

exports("GetClientTelemetry", function()
    return {
        visible = overlayVisible,
        clientTickPeakMs = clientTickPeakMs,
        clientTickSamples = clientTickSamples,
        lastServerSnapshot = lastSnapshot,
    }
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-resmon" then
        print("americasm-resmon client v2 overlay ready")
    end
end)

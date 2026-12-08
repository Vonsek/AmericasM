-- Client-side `/resmon` developer telemetry overlay controller.

local overlayVisible = false
local lastSnapshot = nil
local clientTickPeakMs = 0.0
local clientTickSamples = 0

RegisterNetEvent("cta:resmon:toggle", function(snap)
    overlayVisible = not overlayVisible
    if type(snap) == "table" then
        lastSnapshot = snap
    end
    if ShowHelpText then
        if overlayVisible then
            ShowHelpText(FormatResmonSummary(lastSnapshot))
        else
            ShowHelpText("Resmon overlay hidden.")
        end
    end
end)

RegisterNetEvent("cta:resmon:snapshot", function(snap)
    if type(snap) == "table" then
        lastSnapshot = snap
        if overlayVisible and ShowHelpText then
            ShowHelpText(FormatResmonSummary(lastSnapshot))
        end
    end
end)

OnTick(function(dtMs)
    local dt = tonumber(dtMs)
    if ResmonIsFiniteNumber(dt) and dt >= 0.0 and dt <= 10000.0 then
        clientTickSamples = clientTickSamples + 1
        if dt > clientTickPeakMs then
            clientTickPeakMs = dt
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
        print("americasm-resmon client overlay ready")
    end
end)

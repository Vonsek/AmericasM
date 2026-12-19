-- Chunked NUI message reassembly compatible with `@es_extended/client/modules/wrapper.lua`.

local chunks = {}

if type(RegisterNUICallback) == "function" then
    RegisterNUICallback("__chunk", function(data, cb)
        if type(data) ~= "table" or data.id == nil or type(data.__type) ~= "string" then
            if type(cb) == "function" then
                cb("")
            end
            return
        end
        local id = tostring(data.id)
        chunks[id] = (chunks[id] or "") .. tostring(data.chunk or "")
        if data["end"] then
            local raw = chunks[id]
            chunks[id] = nil
            local msg = json and json.decode and json.decode(raw) or nil
            if type(TriggerEvent) == "function" and type(GetCurrentResourceName) == "function" then
                TriggerEvent(GetCurrentResourceName() .. ":message:" .. data.__type, msg)
            end
        end
        if type(cb) == "function" then
            cb("")
        end
    end)
end

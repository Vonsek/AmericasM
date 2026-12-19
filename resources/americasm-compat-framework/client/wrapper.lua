-- Chunked NUI message reassembly compatible with `@es_extended/client/modules/wrapper.lua`.

local chunks = {}
local MAX_CHUNK_BYTES = 1024 * 1024

if type(RegisterNUICallback) == "function" then
    RegisterNUICallback("__chunk", function(data, cb)
        if type(data) ~= "table" or data.id == nil or type(data.__type) ~= "string" then
            if type(cb) == "function" then
                cb("")
            end
            return
        end
        local id = tostring(data.id)
        local next_chunk = (chunks[id] or "") .. tostring(data.chunk or "")
        if #next_chunk > MAX_CHUNK_BYTES then
            chunks[id] = nil
            if type(cb) == "function" then
                cb("")
            end
            return
        end
        chunks[id] = next_chunk
        if data["end"] then
            local raw = chunks[id]
            chunks[id] = nil
            local msg = nil
            if json and type(json.decode) == "function" then
                local ok, decoded = pcall(json.decode, raw)
                if ok then
                    msg = decoded
                end
            end
            if msg ~= nil and type(TriggerEvent) == "function" and type(GetCurrentResourceName) == "function" then
                TriggerEvent(GetCurrentResourceName() .. ":message:" .. data.__type, msg)
            end
        end
        if type(cb) == "function" then
            cb("")
        end
    end)
end

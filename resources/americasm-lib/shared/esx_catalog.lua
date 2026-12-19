-- Compatibility shim for `@esx_lib/imports/catalog/bootstrap.lua`.
-- SQL schemas in AmericasM are applied via `americasm_mysql_schema.lua` on server start.

ESXCatalog = ESXCatalog or {
    awaitReady = function()
        return true
    end,
    isReady = function()
        return true
    end,
}

if type(TriggerEvent) == "function" then
    TriggerEvent("esx:sqlCatalogReady", {})
end

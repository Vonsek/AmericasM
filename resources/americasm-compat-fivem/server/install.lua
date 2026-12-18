-- Installs FiveM-style globals into the importing resource's server VM.
-- Resources converted from fxmanifest.lua import this after the shared and server compat files,
-- so `Citizen.Await`, `json`, `vector3`, `GetPlayers`, `CreateVehicle`... exist before their
-- own scripts run. Native AmericasM globals are not replaced, except a few that are wrapped so FiveM scripts see the same data (state bag change handlers, and on the server the player identifier list); see Compat.InstallGlobals.

if type(Compat) == "table" and type(Compat.InstallGlobals) == "function" then
    Compat.InstallGlobals()
end

if type(Compat) == "table" and type(Compat.InstallCfxLua) == "function" then
    Compat.InstallCfxLua()
end

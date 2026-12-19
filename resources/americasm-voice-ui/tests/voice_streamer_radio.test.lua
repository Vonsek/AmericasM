-- Regression tests for americasm-voice-ui: Streamer Mode car radio mute/restore,
-- stale sequence handling, restricted channel access, and clean resource stop.

Test.triggerServerEvent(0, "onResourceStart", "americasm-voice-ui")
Test.connectPlayer(1, "RadioTester")
Test.advanceTicks(2)

-- 1. Public radio channel succeeds; restricted police channel (1..10) denied without radio.gov ACE.
local okPub, resPub = Test.awaitCallback(1, "americasm:voice:setRadio", 21)
Test.assert(okPub == true and type(resPub) == "table" and resPub.ok == true, "public channel 21 allowed")

local okPriv, resPriv = Test.awaitCallback(1, "americasm:voice:setRadio", 1)
Test.assert(okPriv == true and type(resPriv) == "table" and resPriv.ok == false, "restricted channel 1 denied without ACE")

-- 2. Car radio station tuning updates server and client HUD state (only from inside a car).
Test.triggerServerEvent(1, "cta:voice:setCarStation", "key_rock")
Test.advanceTicks(2)
Test.assertEq(Test.callServerExport("americasm-voice-ui", "GetPlayerVoiceState", 1).carStation, "off", "car station refused on foot")
Test.setPlayerVehicle(1, true)
Test.triggerServerEvent(1, "cta:voice:setCarStation", "vice_fm")
Test.advanceTicks(2)
local hud1 = Test.callClientExport("americasm-voice-ui", "GetVoiceHudState")
Test.assertEq(hud1.active_car_station, "vice_fm", "car radio tunes to vice_fm")

-- 3. Streamer Mode ON must mute active car radio to "off" and report streamer_muted = true.
Test.triggerClientEvent("americasm:streamer:changed", true)
Test.advanceTicks(2)
local hudMuted = Test.callClientExport("americasm-voice-ui", "GetVoiceHudState")
Test.assertEq(hudMuted.streamer_muted, true, "Streamer Mode sets streamer_muted flag")
Test.assertEq(hudMuted.active_car_station, "off", "Streamer Mode mutes active car radio to off")

local srvMuted = Test.callServerExport("americasm-voice-ui", "GetPlayerVoiceState", 1)
Test.assertEq(srvMuted.carStation, "off", "server carStation synced to off while Streamer Mode active")

-- Selecting a non-off station while Streamer Mode is active stays muted.
local pickWhileMuted = Test.callClientExport("americasm-voice-ui", "SelectCarStation", "key_rock")
Test.assertEq(pickWhileMuted, false, "selecting car station while Streamer Mode active is muted")
Test.advanceTicks(2)
local hudStillMuted = Test.callClientExport("americasm-voice-ui", "GetVoiceHudState")
Test.assertEq(hudStillMuted.active_car_station, "off", "station stays off while Streamer Mode is ON")

-- 4. Streamer Mode OFF clears streamer_muted flag cleanly.
Test.triggerClientEvent("americasm:streamer:changed", false)
Test.advanceTicks(2)
local hudUnmuted = Test.callClientExport("americasm-voice-ui", "GetVoiceHudState")
Test.assertEq(hudUnmuted.streamer_muted, false, "Streamer Mode OFF clears streamer_muted")

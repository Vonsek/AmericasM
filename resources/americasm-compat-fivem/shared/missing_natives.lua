-- FiveM natives the compat layer has no behaviour for yet, so a converted FiveM script that
-- calls one keeps running instead of stopping at "attempt to call a nil value". Each name warns
-- once in F8 / the server console and returns a neutral value: nothing for setters and actions,
-- false for Is/Has/Does checks, 0 for handles and counts, "" for names, a zero vector for
-- positions. "...Loaded" checks answer true so `while not HasXLoaded() do Wait(0) end` loops end.
--
-- The names come from the FiveM corpus report (tools/compat-corpus.sh: names popular resources
-- call that exist nowhere here); only derived names, no FiveM code. These are NOT real globals:
-- they answer only when nothing else defines the name (a later real implementation, the game's
-- own native or the script's own function always wins), and the compat score does not count
-- them as supported.

Compat = Compat or {}

local missing = {
    ActivateRockstarEditor = "-",
    AddAmmoToPed = "-",
    AddDoorToSystem = "-",
    AddPedDecorationFromHashes = "-",
    AddReplaceTexture = "-",
    AddTextComponentScaleform = "-",
    AnimpostfxPlay = "-",
    AnimpostfxStop = "-",
    BeginScaleformMovieMethod = "-",
    BeginTextCommandDisplayText = "-",
    BeginTextCommandPrint = "-",
    BeginTextCommandScaleformString = "-",
    BlockWeaponWheelThisFrame = "-",
    CastRayPointToPoint = "-",
    ClearDrawOrigin = "-",
    ClearPedDecorations = "-",
    ClearPedProp = "-",
    ClearPrints = "-",
    ClearVehicleCustomPrimaryColour = "-",
    ClearVehicleCustomSecondaryColour = "-",
    CreateObject = 0,
    CreatePed = 0,
    CreatePedInsideVehicle = 0,
    CreateVehicle = 0,
    CreateVehicleServerSetter = 0,
    CreateWeaponObject = 0,
    DecorGetFloat = "-",
    DecorSetFloat = "-",
    DeleteWaypoint = "-",
    DisableIdleCamera = "-",
    DisablePlayerVehicleRewards = "-",
    DisableVehiclePassengerIdleCamera = "-",
    DisplayAmmoThisFrame = "-",
    DisplayHelpTextThisFrame = "-",
    DisplayOnscreenKeyboard = "-",
    DistantCopCarSirens = "-",
    DoesExtraExist = false,
    DoesRelationshipGroupExist = false,
    DoesVehicleUseFuel = false,
    DoorSystemSetAutomaticRate = "-",
    DoorSystemSetDoorState = "-",
    DoorSystemSetHoldOpen = "-",
    DrawLine = "-",
    DrawPoly = "-",
    DrawRect = "-",
    DrawScaleformMovieFullscreen = "-",
    DrawScaleformMovie_3d = "-",
    EnableDispatchService = "-",
    EndFindObject = "-",
    EndScaleformMovieMethod = "-",
    EndTextCommandDisplayText = "-",
    EndTextCommandPrint = "-",
    EndTextCommandScaleformString = "-",
    FindFirstObject = "-",
    FindNextObject = "-",
    FreezeEntityPosition = "-",
    GetAllVehicleModels = 0,
    GetAmmoInPedWeapon = 0,
    GetAnimDuration = 0,
    GetBlipInfoIdCoord = "v",
    GetCamActiveViewModeContext = 0,
    GetCamViewModeForContext = 0,
    GetCharacterId = 0,
    GetClosestPed = 0,
    GetControlInstructionalButton = 0,
    GetDisplayNameFromVehicleModel = 0,
    GetDriftTyresEnabled = 0,
    GetEntityPlayerIsFreeAimingAt = "a",
    GetEntityRoutingBucket = 0,
    GetFirstBlipInfoId = 0,
    GetFollowPedCamViewMode = 0,
    GetHudComponentSize = "v",
    GetIsVehiclePrimaryColourCustom = 0,
    GetIsVehicleSecondaryColourCustom = 0,
    GetLabelText = "",
    GetLiveryName = "",
    GetMakeNameFromVehicleModel = 0,
    GetModTextLabel = "",
    GetNameOfZone = "",
    GetNorthRadarBlip = 0,
    GetNumHairColors = 0,
    GetNumHeadOverlayValues = 0,
    GetNumMakeupColors = 0,
    GetNumberOfPedDrawableVariations = 0,
    GetNumberOfPedPropDrawableVariations = 0,
    GetNumberOfPedPropTextureVariations = 0,
    GetNumberOfPedTextureVariations = 0,
    GetOnscreenKeyboardResult = "",
    GetPedArmour = 0,
    GetPedDrawableVariation = 0,
    GetPedEyeColor = 0,
    GetPedFaceFeature = 0,
    GetPedHairColor = 0,
    GetPedHairHighlightColor = 0,
    GetPedHairRgbColor = 0,
    GetPedHeadOverlayData = 0,
    GetPedHeadOverlayNum = 0,
    GetPedMakeupRgbColor = 0,
    GetPedPaletteVariation = 0,
    GetPedPropIndex = 0,
    GetPedPropTextureIndex = 0,
    GetPedTextureVariation = 0,
    GetPlayerServerId = 0,
    GetPlayerSprintStaminaRemaining = 0,
    GetPlayerUnderwaterTimeRemaining = 0,
    GetProfileSetting = 0,
    GetRaycastResult = "r",
    GetResourcePath = "",
    GetSelectedPedWeapon = 0,
    GetShapeTestResultEx = "r",
    GetSoundId = 0,
    GetStreetNameAtCoord = "z2",
    GetStreetNameFromHashKey = "",
    GetVehicleBodyHealth = 0,
    GetVehicleClass = 0,
    GetVehicleClassFromName = "",
    GetVehicleCurrentRpm = 0,
    GetVehicleCustomPrimaryColour = 0,
    GetVehicleCustomSecondaryColour = 0,
    GetVehicleDashboardColour = 0,
    GetVehicleDirtLevel = 0,
    GetVehicleEngineHealth = 0,
    GetVehicleExtraColours = 0,
    GetVehicleHandbrake = 0,
    GetVehicleInteriorColor = 0,
    GetVehicleInteriorColour = 0,
    GetVehicleLivery = 0,
    GetVehicleMod = 0,
    GetVehicleModColor_1 = 0,
    GetVehicleModColor_2 = 0,
    GetVehicleModVariation = 0,
    GetVehicleNeonLightsColour = 0,
    GetVehicleNumberPlateTextIndex = 0,
    GetVehicleOilLevel = 0,
    GetVehiclePedIsTryingToEnter = 0,
    GetVehiclePetrolTankHealth = 0,
    GetVehicleRoofLivery = 0,
    GetVehicleSteeringAngle = 0,
    GetVehicleType = 0,
    GetVehicleTyreSmokeColor = 0,
    GetVehicleWheelSize = "v",
    GetVehicleWheelType = 0,
    GetVehicleWheelWidth = 0,
    GetVehicleWindowTint = 0,
    GetVehicleXenonLightsColor = 0,
    GetVehicleXenonLightsCustomColor = 0,
    GiveWeaponComponentToPed = "-",
    GiveWeaponComponentToWeaponObject = "-",
    GiveWeaponToPed = "-",
    HasPedBeenDamagedByWeapon = false,
    HasScaleformMovieLoaded = true,
    HasStreamedTextureDictLoaded = true,
    HaveAllStreamingRequestsCompleted = true,
    HideHelpTextThisFrame = "-",
    HideHudAndRadarThisFrame = "-",
    HideHudComponentThisFrame = "-",
    HudWeaponWheelIgnoreSelection = "-",
    InvalidateIdleCam = "-",
    InvalidateVehicleIdleCam = "-",
    IsNetworkLoadingScene = false,
    IsObjectNearPoint = false,
    IsPedCurrentWeaponSilenced = false,
    IsPedInAnyHeli = false,
    IsPedInAnyPlane = false,
    IsPedInjured = false,
    IsPlayerInGroup = false,
    IsThisModelABicycle = false,
    IsThisModelABike = false,
    IsToggleModOn = false,
    IsVehicleDoorDamaged = false,
    IsVehicleEngineOn = false,
    IsVehicleExtraTurnedOn = false,
    IsVehicleNeonLightEnabled = false,
    LoadInterior = "-",
    N_0x4e096588b13ffeca = 0,
    NetToEnt = 0,
    NetworkDoesEntityExistWithNetworkId = false,
    NetworkEndTutorialSession = "-",
    NetworkGetEntityKillerOfPlayer = "-",
    NetworkGetEntityOwner = "-",
    NetworkIsInTutorialSession = false,
    NetworkRegisterEntityAsNetworked = "-",
    NetworkSessionLeaveSinglePlayer = "-",
    NetworkSetFriendlyFireOption = "-",
    NetworkSetLocalPlayerSyncLookAt = "-",
    NetworkStartSoloTutorialSession = "-",
    PlayEntityAnim = "-",
    PlayPain = "-",
    PlayPedAmbientSpeechNative = "-",
    PlaySound = "-",
    PlaySoundFromCoord = "-",
    PlaySoundFromEntity = "-",
    PlaySoundFrontend = "-",
    PlayerId = 0,
    PopScaleformMovieFunctionVoid = "-",
    PulseBlip = "-",
    PushScaleformMovieFunction = "-",
    PushScaleformMovieFunctionParameterFloat = "-",
    PushScaleformMovieFunctionParameterInt = "-",
    RegisterRawKeymap = "-",
    ReleaseNamedScriptAudioBank = "-",
    ReleaseSoundId = "-",
    RemoveAllPedWeapons = "-",
    RemoveDoorFromSystem = "-",
    RemoveVehiclesFromGeneratorsInArea = "-",
    RemoveWeaponComponentFromPed = "-",
    RemoveWeaponFromPed = "-",
    RequestAnimSet = 0,
    RequestScaleformMovie = 0,
    RequestScriptAudioBank = 0,
    RequestTaskMoveNetworkStateTransition = 0,
    ResetHudComponentValues = "-",
    ResetPedMovementClipset = "-",
    ResetPedStrafeClipset = "-",
    ResetPedWeaponMovementClipset = "-",
    RestorePlayerStamina = "-",
    ScaleformMovieMethodAddParamBool = "-",
    ScaleformMovieMethodAddParamFloat = "-",
    ScaleformMovieMethodAddParamInt = "-",
    ScaleformMovieMethodAddParamPlayerNameString = "-",
    ScaleformMovieMethodAddParamTextureNameString = "-",
    SetAudioFlag = "-",
    SetBigmapActive = "-",
    SetBlipFlashes = "-",
    SetBlipHighDetail = "-",
    SetBlipRotation = "-",
    SetCamDofStrength = "-",
    SetCamFarDof = "-",
    SetCamNearDof = "-",
    SetCamUseShallowDofMode = "-",
    SetCanAttackFriendly = "-",
    SetCanPedEquipWeapon = "-",
    SetControlNormal = "-",
    SetCreateRandomCopsNotOnScenarios = "-",
    SetCreateRandomCopsOnScenarios = "-",
    SetCursorLocation = "-",
    SetDefaultVehicleNumberPlateTextPattern = "-",
    SetDrawOrigin = "-",
    SetDriftTyresEnabled = "-",
    SetEntityAsMissionEntity = "-",
    SetEntityDrawOutline = "-",
    SetEntityDrawOutlineColor = "-",
    SetEntityOrphanMode = "-",
    SetFarDrawVehicles = "-",
    SetFlash = "-",
    SetFloatingHelpTextStyle = "-",
    SetFloatingHelpTextWorldPosition = "-",
    SetFocusArea = "-",
    SetFollowPedCamViewMode = "-",
    SetFrontendActive = "-",
    SetFuelConsumptionRateMultiplier = "-",
    SetFuelConsumptionState = "-",
    SetGarbageTrucks = "-",
    SetHudComponentPosition = "-",
    SetHudComponentSize = "-",
    SetMinimapClipType = "-",
    SetMinimapComponentPosition = "-",
    SetNetworkIdCanMigrate = "-",
    SetNewWaypoint = "-",
    SetNightvision = "-",
    SetParticleFxLoopedEvolution = "-",
    SetPauseMenuActive = "-",
    SetPedAmmo = "-",
    SetPedAoBlobRendering = "-",
    SetPedArmour = "-",
    SetPedCanLosePropsOnDamage = "-",
    SetPedCoordsKeepVehicle = "-",
    SetPedDefaultComponentVariation = "-",
    SetPedDropsWeaponsWhenDead = "-",
    SetPedEyeColor = "-",
    SetPedFaceFeature = "-",
    SetPedFleeAttributes = "-",
    SetPedHeadBlendData = "-",
    SetPedHeadOverlayColor = "-",
    SetPedHelmet = "-",
    SetPedInfiniteAmmo = "-",
    SetPedIntoVehicle = "-",
    SetPedMinGroundTimeForStungun = "-",
    SetPedMovementClipset = "-",
    SetPedPropIndex = "-",
    SetPedStealthMovement = "-",
    SetPedStrafeClipset = "-",
    SetPedSuffersCriticalHits = "-",
    SetPedToRagdoll = "-",
    SetPedToRagdollWithFall = "-",
    SetPedWeaponTintIndex = "-",
    SetPlayerCanDoDriveBy = "-",
    SetPlayerControl = "-",
    SetPlayerHealthRechargeLimit = "-",
    SetPlayerInvincible = "-",
    SetPlayerSprint = "-",
    SetPtfxAssetNextCall = "-",
    SetRadarZoom = "-",
    SetRunSprintMultiplierForPlayer = "-",
    SetScaleformMovieAsNoLongerNeeded = "-",
    SetScenarioTypeEnabled = "-",
    SetSeethrough = "-",
    SetStreamedTextureDictAsNoLongerNeeded = "-",
    SetTaskMoveNetworkSignalBool = "-",
    SetTaskMoveNetworkSignalFloat = "-",
    SetTextCentre = "-",
    SetTextColour = "-",
    SetTextDropShadow = "-",
    SetTextFont = "-",
    SetTextOutline = "-",
    SetTextScale = "-",
    SetTimecycleModifier = "-",
    SetUseHiDof = "-",
    SetUserRadioControlEnabled = "-",
    SetVehRadioStation = "-",
    SetVehicleAlarmTimeLeft = "-",
    SetVehicleColours = "-",
    SetVehicleCustomPrimaryColour = "-",
    SetVehicleCustomSecondaryColour = "-",
    SetVehicleDashboardColor = "-",
    SetVehicleDashboardColour = "-",
    SetVehicleDoorsLocked = "-",
    SetVehicleExtra = "-",
    SetVehicleExtraColours = "-",
    SetVehicleInteriorColor = "-",
    SetVehicleInteriorColour = "-",
    SetVehicleLivery = "-",
    SetVehicleMod = "-",
    SetVehicleModColor_1 = "-",
    SetVehicleModColor_2 = "-",
    SetVehicleNeedsToBeHotwired = "-",
    SetVehicleNeonLightEnabled = "-",
    SetVehicleNeonLightsColour = "-",
    SetVehicleNumberPlateTextIndex = "-",
    SetVehicleOilLevel = "-",
    SetVehicleRoofLivery = "-",
    SetVehicleSearchlight = "-",
    SetVehicleTyreSmokeColor = "-",
    SetVehicleWheelHealth = "-",
    SetVehicleWheelSize = "-",
    SetVehicleWheelType = "-",
    SetVehicleWheelWidth = "-",
    SetVehicleWindowTint = "-",
    SetVehicleXenonLightsColor = "-",
    SetVehicleXenonLightsCustomColor = "-",
    SetWeaponObjectTintIndex = "-",
    ShowHeadingIndicatorOnBlip = "-",
    StartAudioScene = 0,
    StartNetworkedParticleFxNonLoopedAtCoord = 0,
    StartParticleFxLoopedAtCoord = 0,
    StartParticleFxLoopedOnEntity = 0,
    StartParticleFxLoopedOnEntityBone = 0,
    StartParticleFxNonLoopedAtCoord = 0,
    StartParticleFxNonLoopedOnEntity = 0,
    StartParticleFxNonLoopedOnPedBone = 0,
    StartRecording = 0,
    StartScreenEffect = 0,
    StopRecordingAndDiscardClip = "-",
    StopRecordingAndSaveClip = "-",
    StopResource = "-",
    TaskGoStraightToCoord = "-",
    TaskMoveNetworkByName = "-",
    TaskPlayAnim = "-",
    TaskReactAndFleePed = "-",
    TaskSmartFleePed = "-",
    TaskStartScenarioInPlace = "-",
    TaskWarpPedIntoVehicle = "-",
    ToggleUsePickupsForPlayer = "-",
    ToggleVehicleMod = "-",
    TriggerScreenblurFadeIn = "-",
    TriggerScreenblurFadeOut = "-",
    UpdateOnscreenKeyboard = 2,
    UseParticleFxAssetNextCall = "-",
}
Compat.MissingNatives = missing

local warned = {}
local zero3 = nil

local function result(name, code)
    if not warned[name] then
        warned[name] = true
        print(string.format(
            "[compat-fivem] %s is not available on AmericasM yet; the call does nothing here", name))
    end
    if code == "-" then
        return nil
    elseif code == "v" then
        zero3 = zero3 or (vector3 and vector3(0.0, 0.0, 0.0)) or { x = 0.0, y = 0.0, z = 0.0 }
        return zero3
    elseif code == "r" then
        -- Shape test result: done, nothing hit.
        local z = result(name, "v")
        return 2, false, z, z, 0
    elseif code == "a" then
        return false, 0
    elseif code == "z2" then
        return 0, 0
    end
    return code
end

local stubs = {}

--- The stand-in for missing FiveM native `name`, or nil when `name` is not one.
function Compat.MissingNativeStub(name)
    local code = missing[name]
    if code == nil then
        return nil
    end
    local fn = stubs[name]
    if fn == nil then
        fn = function()
            return result(name, code)
        end
        stubs[name] = fn
    end
    return fn
end

--- Lets the globals table answer missing FiveM natives with their stand-ins. Keeps an
--- `__index` the globals table already has, which is asked first.
function Compat.InstallMissingNatives()
    if Compat._missingNativesInstalled then
        return false
    end
    local mt = getmetatable(_G)
    if mt ~= nil and type(mt) ~= "table" then
        return false
    end
    mt = mt or {}
    local prev = mt.__index
    mt.__index = function(t, k)
        if prev ~= nil then
            local v
            if type(prev) == "function" then
                v = prev(t, k)
            else
                v = prev[k]
            end
            if v ~= nil then
                return v
            end
        end
        if type(k) == "string" then
            return Compat.MissingNativeStub(k)
        end
        return nil
    end
    setmetatable(_G, mt)
    Compat._missingNativesInstalled = true
    return true
end

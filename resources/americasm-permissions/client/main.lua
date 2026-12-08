-- Client-side permission group sync for americasm-permissions.

local myGroup = PermissionsConfig.defaultGroup

RegisterNetEvent("cta:perms:groupUpdated", function(groupName)
    local grp = NormalizeGroupName(groupName)
    if grp ~= nil then
        myGroup = grp
        if ShowNotification then
            ShowNotification("Role updated: " .. grp)
        end
    end
end)

exports("GetMyGroup", function()
    return myGroup
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-permissions" then
        print("americasm-permissions client ready")
    end
end)

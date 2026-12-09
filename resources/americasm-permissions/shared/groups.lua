-- Shared ACE-style role hierarchy & wildcard permission matcher for americasm-permissions.

PermissionsConfig = {
    defaultGroup = "user",
    -- Other resources allowed to call the MUTATING server exports (SetGroup, AddPrincipal,
    -- RemovePrincipal, GrantPermission, DenyPermission), e.g. { "my-admin-panel" }.
    -- Read-only exports (IsAllowed, GetGroup) are open to every resource.
    trustedExportCallers = {},
    groups = {
        owner = {
            inherits = { "admin" },
            permissions = { "*" },
        },
        admin = {
            inherits = { "mod" },
            permissions = {
                "admin.*",
                "command.*",
                "economy.admin",
                "creator.admin",
                "voice.admin",
                "perms.manage",
            },
        },
        mod = {
            inherits = { "vip" },
            permissions = {
                "admin.kick",
                "admin.freeze",
                "admin.announce",
                "command.kick",
                "command.freeze",
                "command.announce",
                "chat.staff",
            },
        },
        -- radio.gov / radio.ems gate the reserved channels in americasm-voice-ui
        -- (VoiceUiConfig.restrictedChannels). door.police, armory.access and vip.slots are not
        -- checked by any bundled resource; they are defined for server owners' own resources,
        -- e.g. exports["americasm-permissions"]:IsAllowed(src, "door.police").
        police = {
            inherits = { "user" },
            permissions = {
                "job.police",
                "radio.gov",
                "door.police",
                "armory.access",
            },
        },
        ems = {
            inherits = { "user" },
            permissions = {
                "job.ems",
                "radio.ems",
                "medical.revive",
            },
        },
        vip = {
            inherits = { "user" },
            permissions = {
                "vip.queue",
                "vip.slots",
            },
        },
        user = {
            inherits = {},
            permissions = {
                "chat.basic",
                "voice.basic",
            },
        },
    },
}

function NormalizeGroupName(raw)
    if type(raw) ~= "string" then
        return nil
    end
    local key = string.lower(string.gsub(raw, "%s+", ""))
    if PermissionsConfig.groups[key] ~= nil then
        return key
    end
    return nil
end

function MatchesAcePermission(granted, requested)
    if type(granted) ~= "string" or type(requested) ~= "string" then
        return false
    end
    if granted == "*" or granted == requested then
        return true
    end
    if string.sub(granted, -2) == ".*" then
        local prefix = string.sub(granted, 1, -2) -- keep trailing '.'
        return string.sub(requested, 1, #prefix) == prefix
    end
    return false
end

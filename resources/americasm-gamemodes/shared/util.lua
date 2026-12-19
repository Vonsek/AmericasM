-- Small helpers shared by the server and the client.

GM = GM or {}

function GM.dist3(ax, ay, az, bx, by, bz)
    local dx, dy, dz = ax - bx, ay - by, az - bz
    return math.sqrt(dx * dx + dy * dy + dz * dz)
end

-- "4:05" from seconds.
function GM.clock(secs)
    secs = math.max(0, math.floor(tonumber(secs) or 0))
    return string.format("%d:%02d", secs // 60, secs % 60)
end

-- A whole player id from anything a net event or command hands over.
function GM.pid(v)
    local n = tonumber(v)
    if n == nil or n ~= n or n < 1 or n > 0x7FFFFFFF or math.floor(n) ~= n then
        return nil
    end
    return math.floor(n)
end

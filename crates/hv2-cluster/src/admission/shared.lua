local action, ticket, token = ARGV[1], ARGV[2], ARGV[3]
local ttl, holder, limit = tonumber(ARGV[4]) or 0, ARGV[5] or '', tonumber(ARGV[6]) or 0
local lease = tonumber(ARGV[7]) or 0
if lease <= 0 then lease = 15000 end
local live_json = ARGV[8] or ''
local cand_json = ARGV[9] or ''
local req_cpus = tonumber(ARGV[10]) or 1

local time = redis.call('TIME')
local now = tonumber(time[1]) * 1000 + math.floor(tonumber(time[2]) / 1000)

local encoded = redis.call('GET', KEYS[1])
local tickets_in = {}
local res_in = {}
local expired = 0
if encoded then
    local decoded = cjson.decode(encoded)
    if type(decoded) == 'table' then
        if decoded.tickets ~= nil or decoded.reservations ~= nil or decoded.expired ~= nil then
            tickets_in = decoded.tickets or {}
            res_in = decoded.reservations or {}
            expired = tonumber(decoded.expired) or 0
        else
            -- Backward-compatible rolling-upgrade decode of legacy ticket array.
            tickets_in = decoded
        end
    end
end

local live_set = nil
if live_json ~= '' then
    local parsed = cjson.decode(live_json)
    live_set = {}
    for _, nid in ipairs(parsed) do
        live_set[nid] = true
    end
end

local kept = {}
local active_tokens = {}
local mine = nil
local waiting, oldest = 0, 0
local changed = false
for _, row in ipairs(tickets_in) do
    if row.expires > now then
        if row.id == ticket then
            mine = row
        end
        table.insert(kept, row)
        if row.active > now then
            active_tokens[row.token] = true
            waiting = waiting + 1
            oldest = math.max(oldest, now - (row.enqueued or now))
        else
            if row.dispatch then
                row.dispatch = false
                changed = true
            end
        end
    else
        expired = expired + 1
        changed = true
    end
end

local kept_res = {}
local reserved_cores = 0
local lost_tokens = {}
for _, res in ipairs(res_in) do
    local alive_node = (live_set == nil) or (live_set[res.node] == true)
    if res.expires > now and active_tokens[res.token] and alive_node then
        table.insert(kept_res, res)
        reserved_cores = reserved_cores + (tonumber(res.cpus) or 0)
    else
        lost_tokens[res.token] = true
        changed = true
    end
end
for _, row in ipairs(kept) do
    if row.dispatch and lost_tokens[row.token] then
        row.dispatch = false
        changed = true
    end
end

local function save_state()
    local max_exp = now
    for _, row in ipairs(kept) do max_exp = math.max(max_exp, row.expires) end
    for _, res in ipairs(kept_res) do max_exp = math.max(max_exp, res.expires) end
    if #kept == 0 and #kept_res == 0 then
        if expired == 0 then
            redis.call('DEL', KEYS[1])
        else
            local payload = cjson.encode({tickets = {}, reservations = {}, expired = expired})
            redis.call('SET', KEYS[1], payload, 'PX', 3600000)
        end
    else
        local payload = cjson.encode({tickets = kept, reservations = kept_res, expired = expired})
        redis.call('SET', KEYS[1], payload, 'PX', math.max(max_exp - now, 0) + 3600000)
    end
end

local function drop_my_reservations()
    local filtered = {}
    for _, res in ipairs(kept_res) do
        if res.token ~= token then
            table.insert(filtered, res)
        end
    end
    kept_res = filtered
end

if action == 'stats' then
    if changed and encoded then save_state() end
    return {#kept, waiting, oldest, reserved_cores, expired}
end

if action == 'join' then
    if not mine or mine.holder ~= holder or mine.active > now then
        if #kept >= limit then return {'', 0, 0, ''} end
        mine = {id = token, holder = holder, enqueued = now}
        table.insert(kept, mine)
    end
    mine.token = token
    mine.dispatch = false
    drop_my_reservations()
elseif action == 'finish' then
    -- Token match alone proves exclusive ownership (retries allocate a fresh
    -- token), so a completed create can always clean up its ticket even after
    -- a transient lease lapse.
    if not mine or mine.token ~= token then
        return {'', 0, 0, ''}
    end
elseif not mine or mine.token ~= token or mine.active <= now then
    return {'', 0, 0, ''}
end

if action == 'join' or action == 'poll' or action == 'claim' or action == 'reserve' or action == 'yield' then
    mine.active = now + lease
    mine.expires = mine.active + ttl
elseif action == 'detach' then
    mine.active = 0
    mine.expires = now + ttl
    mine.dispatch = false
    drop_my_reservations()
end

local position, front = 0, 1
local dispatch = nil
for _, row in ipairs(kept) do
    if row.active > now and row.dispatch then dispatch = row end
end
for i, row in ipairs(kept) do
    if row == mine then
        position = i
        if action == 'finish' then
            table.remove(kept, i)
            drop_my_reservations()
        end
        break
    end
    if row.active > now then front = 0 end
end
if dispatch then front = dispatch == mine and 1 or 0 end

local reserved_node = ''
if action == 'claim' and front == 1 then
    mine.dispatch = true
elseif action == 'yield' then
    mine.dispatch = false
    drop_my_reservations()
elseif action == 'poll' then
    for _, res in ipairs(kept_res) do
        if res.token == token then
            res.expires = now + lease
            reserved_node = res.node
        end
    end
elseif action == 'reserve' then
    drop_my_reservations()
    if front == 1 then
        local cands = (cand_json ~= '') and cjson.decode(cand_json) or {}
        local used_slots = {}
        local used_cores = {}
        for _, res in ipairs(kept_res) do
            used_slots[res.node] = (used_slots[res.node] or 0) + 1
            used_cores[res.node] = (used_cores[res.node] or 0) + (tonumber(res.cpus) or 0)
        end
        for _, cand in ipairs(cands) do
            local nid = cand.id
            local free_slots = (tonumber(cand.free_slots) or 0) - (used_slots[nid] or 0)
            local raw_cores = tonumber(cand.free_cores)
            local cores_ok = (raw_cores == nil or raw_cores < 0) or ((raw_cores - (used_cores[nid] or 0)) >= req_cpus)
            if free_slots >= 1 and cores_ok then
                table.insert(kept_res, {
                    token = token,
                    ticket = mine.id,
                    node = nid,
                    cpus = req_cpus,
                    expires = now + lease,
                })
                mine.dispatch = true
                reserved_node = nid
                break
            end
        end
        if reserved_node == '' then
            mine.dispatch = false
        end
    end
end

save_state()
return {mine.id, position, front, reserved_node}

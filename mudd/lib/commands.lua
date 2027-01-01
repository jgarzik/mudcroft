-- Commands library for Mudcroft
-- Provides high-level player commands built on game.* primitives
--
-- Convention: commands return {success, message}; the caller shows `message`
-- to the acting player. Commands only use game.send/game.broadcast for
-- *other* players (broadcasts exclude the actor).

Commands = {}

-- Take an item from the current room into player inventory
-- Returns {success: bool, message: string}
function Commands.take(player_id, item_name)
    local player = game.get_object(player_id)
    if not player then
        return {success = false, message = "Player not found"}
    end

    local room_id = player.parent_id
    if not room_id then
        return {success = false, message = "You are nowhere"}
    end

    -- Find the item in the room
    local item = game.present(item_name, room_id)
    if not item then
        return {success = false, message = "You don't see that here"}
    end

    -- Check if item is takeable: not fixed, and not alive (NPCs, players)
    if (item.metadata and item.metadata.fixed) or game.is_a(item.id, "living") then
        return {success = false, message = "You can't take that"}
    end

    -- Move item to player inventory
    game.move_object(item.id, player_id)

    local name = item.name or item_name

    -- Broadcast to room
    local player_name = player.name or "Someone"
    game.broadcast(room_id, string.format("%s takes %s.", player_name, name), player_id)

    return {success = true, message = string.format("You take %s.", name)}
end

-- Take an item out of a container (a corpse, a chest) in the room or in
-- the player's inventory. item_name "all" takes everything takeable.
-- Returns {success: bool, message: string}
function Commands.take_from(player_id, item_name, container_name)
    local player = game.get_object(player_id)
    if not player then
        return {success = false, message = "Player not found"}
    end
    local room_id = player.parent_id
    if not room_id then
        return {success = false, message = "You are nowhere"}
    end
    local container = game.present(container_name, room_id) or game.present(container_name, player_id)
    if not container or game.is_a(container.id, "living") then
        return {success = false, message = "You don't see that here"}
    end
    -- Containers and corpses only (or an object that opts in), never locked
    local meta = container.metadata or {}
    if not (game.is_a(container.id, "container") or meta.corpse or meta.open_container) then
        return {success = false, message = "You can't take things out of that"}
    end
    if meta.locked then
        return {success = false, message = string.format("The %s is locked", container.name or container_name)}
    end
    local takeable = function(item)
        return not (item.metadata and item.metadata.fixed) and not game.is_a(item.id, "living")
    end
    local items = {}
    if item_name == "all" then
        for _, item in ipairs(game.all_inventory(container.id)) do
            if takeable(item) then
                table.insert(items, item)
            end
        end
        if #items == 0 then
            return {success = false, message = "There is nothing to take"}
        end
    else
        local item = game.present(item_name, container.id)
        if not item then
            return {success = false, message = "That isn't in there"}
        end
        if not takeable(item) then
            return {success = false, message = "You can't take that"}
        end
        items = {item}
    end
    local names = {}
    for _, item in ipairs(items) do
        game.move_object(item.id, player_id)
        table.insert(names, item.name or item_name)
    end
    local what = table.concat(names, ", ")
    local from = container.name or container_name
    local player_name = player.name or "Someone"
    game.broadcast(room_id, string.format("%s takes %s from %s.", player_name, what, from), player_id)
    return {success = true, message = string.format("You take %s from %s.", what, from)}
end

-- Drop an item from player inventory into the current room
-- Returns {success: bool, message: string}
function Commands.drop(player_id, item_name)
    local player = game.get_object(player_id)
    if not player then
        return {success = false, message = "Player not found"}
    end

    local room_id = player.parent_id
    if not room_id then
        return {success = false, message = "You are nowhere"}
    end

    -- Find the item in player inventory
    local item = game.present(item_name, player_id)
    if not item then
        return {success = false, message = "You don't have that"}
    end

    -- Move item to room
    game.move_object(item.id, room_id)

    local name = item.name or item_name

    -- Broadcast to room
    local player_name = player.name or "Someone"
    game.broadcast(room_id, string.format("%s drops %s.", player_name, name), player_id)

    return {success = true, message = string.format("You drop %s.", name)}
end

-- Give an item to another player
-- Returns {success: bool, message: string}
function Commands.give(player_id, item_name, target_name)
    local player = game.get_object(player_id)
    if not player then
        return {success = false, message = "Player not found"}
    end

    local room_id = player.parent_id
    if not room_id then
        return {success = false, message = "You are nowhere"}
    end

    -- Find the item in player inventory
    local item = game.present(item_name, player_id)
    if not item then
        return {success = false, message = "You don't have that"}
    end

    -- Find the target in the room
    local target = game.present(target_name, room_id)
    if not target then
        return {success = false, message = "They're not here"}
    end

    -- Check if target can receive items (is living)
    if not game.is_a(target.id, "living") and not game.is_a(target.id, "player") then
        return {success = false, message = "You can't give things to that"}
    end

    -- Move item to target inventory
    game.move_object(item.id, target.id)

    local item_display = item.name or item_name
    local target_display = target.name or target_name
    local player_name = player.name or "Someone"

    game.send(target.id, string.format("%s gives you %s.", player_name, item_display))

    return {success = true, message = string.format("You give %s to %s.", item_display, target_display)}
end

-- A creature's health in words, or nil for something without HP
local function condition(thing)
    local meta = thing.metadata or {}
    local hp = tonumber(meta.hp)
    if not hp then
        return nil
    end
    local share = hp / math.max(tonumber(meta.max_hp) or hp, 1)
    if share >= 1 then return "unhurt" end
    if share >= 0.75 then return "lightly hurt" end
    if share >= 0.4 then return "wounded" end
    if share >= 0.15 then return "badly wounded" end
    return "close to death"
end

-- Names of the things inside `id`, leaving out those `skip` picks
local function names_inside(id, skip)
    local names = {}
    for _, obj in ipairs(game.all_inventory(id)) do
        if not (skip and skip(obj)) then
            table.insert(names, obj.name or obj.class)
        end
    end
    table.sort(names)
    return names
end

-- Describe a living thing: how hurt it is and what it visibly uses
local function describe_living(thing, name, lines)
    local health = condition(thing)
    if health then
        table.insert(lines, string.format("%s is %s.", name, health))
    end
    local gear = names_inside(thing.id, function(obj)
        return not (obj.metadata and obj.metadata.equipped_by == thing.id)
    end)
    if #gear > 0 then
        table.insert(lines, string.format("%s is using: %s.", name, table.concat(gear, ", ")))
    end
end

-- Describe what is in a container or corpse (as take_from sees it)
local function describe_contents(thing, lines)
    local meta = thing.metadata or {}
    if not (game.is_a(thing.id, "container") or meta.corpse or meta.open_container) then
        return
    end
    if meta.locked then
        table.insert(lines, "It is locked.")
        return
    end
    local inside = names_inside(thing.id)
    local list = #inside > 0 and table.concat(inside, ", ") or "nothing"
    table.insert(lines, "Inside: " .. list .. ".")
end

-- The room as text: description, exits and contents
local function describe_room(player)
    local room = player.parent_id and game.get_object(player.parent_id)
    if not room then
        return {success = false, message = "You are nowhere"}
    end
    local lines = {room.description or "You see nothing special."}
    local exits = {}
    for direction in pairs(room.metadata and room.metadata.exits or {}) do
        table.insert(exits, direction)
    end
    if #exits > 0 then
        table.sort(exits)
        table.insert(lines, "Exits: " .. table.concat(exits, ", "))
    end
    local contents = names_inside(room.id, function(obj) return obj.id == player.id end)
    if #contents > 0 then
        table.insert(lines, "You see: " .. table.concat(contents, ", "))
    end
    return {success = true, message = table.concat(lines, "\n")}
end

-- Look at something in the room or inventory. target_id, if given, says
-- exactly which object is meant; without any target it is the room.
-- Returns {success: bool, message: string}
function Commands.look(player_id, target_name, target_id)
    local player = game.get_object(player_id)
    if not player then
        return {success = false, message = "Player not found"}
    end
    local target
    if target_id then
        target = game.get_object(target_id)
    elseif not target_name or target_name == "" then
        return describe_room(player)
    else
        if player.parent_id then
            target = game.present(target_name, player.parent_id)
        end
        target = target or game.present(target_name, player_id)
    end
    if not target then
        return {success = false, message = "You don't see that here."}
    end

    local name = target.name or target.class
    local lines = {name}
    if target.description and target.description ~= "" then
        table.insert(lines, target.description)
    else
        table.insert(lines, "You see nothing special.")
    end
    if game.is_a(target.id, "living") then
        describe_living(target, name, lines)
    else
        describe_contents(target, lines)
    end
    return {success = true, message = table.concat(lines, "\n")}
end

-- Flee: leave through a random exit, ending one's fight (the engine's
-- game.flee; the universe's flee_fail_percent may make it fail)
-- Returns {success: bool, message: string}
function Commands.flee(player_id)
    local dir, why = game.flee(player_id)
    if not dir then
        return {success = false, message = why}
    end
    return {success = true, message = string.format("You flee %s!", dir)}
end

-- Say something to the room
-- Returns {success: bool, message: string}
function Commands.say(player_id, message)
    local player = game.get_object(player_id)
    if not player then
        return {success = false}
    end

    local room_id = player.parent_id
    if not room_id then
        return {success = false}
    end

    local player_name = player.name or "Someone"
    game.broadcast(room_id, string.format('%s says, "%s"', player_name, message), player_id)

    return {success = true, message = string.format('You say, "%s"', message)}
end

-- Show player inventory
-- Returns {success: bool, items: table, message: string}
function Commands.inventory(player_id)
    local player = game.get_object(player_id)
    if not player then
        return {success = false, items = {}, message = "Player not found"}
    end

    local contents = game.all_inventory(player_id)
    local items = {}

    for _, obj in ipairs(contents) do
        table.insert(items, {
            id = obj.id,
            name = obj.name or obj.class,
            description = obj.description
        })
    end

    if #items == 0 then
        return {success = true, items = items, message = "You are carrying nothing."}
    end

    local msg = "You are carrying:\n"
    for _, item in ipairs(items) do
        msg = msg .. "  " .. item.name .. "\n"
    end

    return {success = true, items = items, message = msg}
end

-- Use an item
-- Returns {success: bool, message: string}
function Commands.use(player_id, item_name, target_name)
    local player = game.get_object(player_id)
    if not player then
        return {success = false, message = "Player not found"}
    end

    -- Find the item
    local item = game.present(item_name, player_id)
    if not item then
        return {success = false, message = "You don't have that"}
    end

    -- Find target if specified
    local target_id = nil
    if target_name then
        local target = game.present(target_name, player.parent_id)
        if target then
            target_id = target.id
        else
            target = game.present(target_name, player_id)
            if target then
                target_id = target.id
            end
        end
    end

    -- Its on_use (as its owner); a string reply is the message
    local result = game.use_object(item.id, player_id, "use", target_id)
    if type(result) == "table" then
        return result
    end
    if result ~= nil and result ~= "nil" then
        return {success = true, message = tostring(result)}
    end
    return {success = false, message = "You can't use that."}
end

return Commands

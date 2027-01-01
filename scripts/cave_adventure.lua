-- The sample world: a village, a cave, a troll and a stolen crown.
--
-- Load it with "Create world" in the web client, or over HTTP with
-- POST /universe/create {"script": "cave_adventure.lua",
-- "portal": "/rooms/cave-entrance"}. Players start at the cave entrance.
--
-- The quest: the village elder wants the crown back that the Cave Troll
-- took. Buy the Troll Slayer with what the cave gives, kill the troll, take
-- the crown from its corpse, and give it to the elder.
--
-- It is also an example to copy from: a shop that asks for payment, a quest
-- that rewards each player once, and a world that restocks itself so that
-- the next player can play it too. All code here runs as whoever ran this
-- script; they need to be an admin of the universe (for the credits).

local function make(path, class, parent, props)
    local object = game.create_object(path, class, parent, props)
    assert(not object.error, path .. ": " .. tostring(object.error))
    return object.id
end

---------------------------------------------------------------------------
-- Object code
---------------------------------------------------------------------------

-- Keeps what its `stock` lists in the object: a room's treasure, the crown
-- on the troll. Runs every `reset_seconds`, and when the troll comes back.
local restock = game.store_code([=[
local function restock(a)
    local me = game.get_object(a.object_id)
    -- A dead creature is nowhere until it respawns
    if me.class ~= "room" and not me.parent_id then return end

    local here = {}
    for _, thing in ipairs(game.all_inventory(me.id)) do
        -- (a thing may have no name)
        local name = thing.name or thing.class
        here[name] = (here[name] or 0) + 1
    end
    for _, want in ipairs(me.metadata.stock) do
        for n = (here[want.props.name] or 0) + 1, want.count or 1 do
            local path = want.path .. "-" .. n .. "-" .. game.time()
            game.create_object(path, want.class, me.id, want.props)
        end
    end
end

return {
    on_reset = restock,
    on_move = restock,
}
]=])

local potion = game.store_code([=[
return {
    on_use = function(a)
        local me = game.get_object(a.object_id)
        -- a.actor_id is only what the caller says: trust it if it holds this
        if not a.actor_id or me.parent_id ~= a.actor_id then
            return "Pick it up first."
        end
        local hp = game.heal(a.actor_id, game.roll_dice(me.metadata.heal_dice))
        game.delete_object(me.id)
        return "You drink the potion. Warmth spreads through you. (HP: "
            .. hp .. ")"
    end,
}
]=])

-- Sells `goods` and buys what `wanted` prices, out of its own credits
local shopkeeper = game.store_code([=[
local function price_list(a)
    local me = game.get_object(a.object_id)
    local lines = {"The shopkeeper points at a slate:"}
    for _, good in ipairs(me.metadata.goods) do
        table.insert(lines, string.format("  buy %s - %d credits (%s)",
            good.word, good.price, good.props.name))
    end
    for _, want in ipairs(me.metadata.wanted) do
        table.insert(lines, string.format("  sell %s - I pay %d credits",
            want.word, want.price))
    end
    return table.concat(lines, "\n")
end

-- The entry of `list` whose word is in what the player typed
local function pick(list, typed)
    typed = (typed or ""):lower()
    for index, entry in ipairs(list) do
        if typed:find(entry.word, 1, true) then return entry, index end
    end
end

return {
    list = price_list,
    talk = price_list,

    buy = function(a)
        local me = game.get_object(a.object_id)
        local good, index = pick(me.metadata.goods, a.args)
        if not good then return price_list(a) end
        -- The player is asked; `sold` runs only if they pay
        game.request_payment(good.price, "the " .. good.props.name, "sold",
            tostring(index))
    end,

    sold = function(a)
        local me = game.get_object(a.object_id)
        local good = me.metadata.goods[tonumber(a.data)]
        local path = "/items/" .. good.word .. "-" .. a.payment_id
        local thing = game.create_object(path, good.class, a.actor_id,
            good.props)
        -- An error here undoes the payment
        assert(not thing.error, thing.error)
        return "The shopkeeper hands you the " .. good.props.name .. "."
            .. (good.hint and " " .. good.hint or "")
    end,

    sell = function(a)
        local me = game.get_object(a.object_id)
        local want = pick(me.metadata.wanted, a.args)
        if not want then
            return 'The shopkeeper shrugs. "Not my kind of thing."'
        end
        for _, item in ipairs(game.all_inventory(a.actor_id)) do
            -- Only the cave's own: anyone may give a stone this name
            if item.name == want.name and item.owner_id == me.owner_id then
                local account = a.actor_id:match("^/players/p%-(.+)$")
                local paid = game.transfer_credits("object", account,
                    want.price)
                if not paid then
                    return '"Come back later, my till is empty."'
                end
                game.delete_object(item.id)
                return string.format("You sell the %s for %d credits.",
                    want.name, want.price)
            end
        end
        return "You have no " .. want.name .. "."
    end,

    -- Trade must not stop because the till ran dry
    on_reset = function(a)
        local short = 200 - game.object_credits()
        if short > 0 then game.admin_grant_credits(a.object_id, short) end
    end,
}
]=])

local elder = game.store_code([=[
local function player_object(account)
    return account and game.get_object("/players/p-" .. account)
end

return {
    talk = function(a)
        local player = game.get_object(a.actor_id)
        if player.metadata.crown_returned then
            return '"The crown is safe again, thanks to you, '
                .. player.name .. '."'
        end
        if game.present("Ancient Gold Crown", a.actor_id) then
            return '"You have it! Please, give the crown to me."'
                .. "\n(give crown to elder)"
        end
        return 'The elder sighs. "A troll in the cave took our crown. Bring'
            .. ' it back, and the village will reward you. But do not face'
            .. ' it with a rusty sword: the shopkeeper has a better one, and'
            .. ' pays for what you find in the cave."'
    end,

    -- `give crown to elder` moves it here; moved_by is the giver's account
    on_enter = function(a)
        local item = game.get_object(a.moved_id)
        local me = game.get_object(a.object_id)
        local player = player_object(a.moved_by)
        if not item or not player then return end

        local crown = item.name == "Ancient Gold Crown"
            and item.owner_id == me.owner_id
        if not crown then
            game.move_object(item.id, player.id)
            game.send(player.id, "The elder hands it back to you.")
            return
        end
        game.delete_object(item.id)
        if player.metadata.crown_returned then
            game.send(player.id, '"Another one? That troll is a thief with'
                .. ' ambition. Thank you again."')
            return
        end
        game.update_object(player.id, {
            crown_returned = true,
            xp = (player.metadata.xp or 0) + 100,
        })
        game.admin_grant_credits(a.moved_by, 100)
        game.send(player.id, 'The elder lifts the crown with shaking hands.'
            .. ' "You have done what none of us dared."\n'
            .. "You gain 100 credits and 100 experience. Quest complete!")
        game.broadcast(me.parent_id, player.name
            .. " has brought back the village's crown!", player.id)
    end,
}
]=])

---------------------------------------------------------------------------
-- Places
---------------------------------------------------------------------------

make("/regions/dark-caves", "region", nil, {
    name = "Dark Caves",
    environment_type = "cave",
})
make("/regions/village", "region", nil, {
    name = "Hillfoot Village",
    environment_type = "village",
})

local CAVES, VILLAGE = "/regions/dark-caves", "/regions/village"

-- A room that keeps `stock` in it, if given, looking every `every` seconds
local function room(path, region, name, description, exits, stock, every)
    return make(path, "room", nil, {
        name = name,
        description = description,
        region_id = region,
        exits = exits,
        stock = stock,
        reset_seconds = stock and every,
        code_hash = stock and restock,
    })
end

room("/rooms/cave-entrance", CAVES, "Cave Entrance",
    "A dark opening in the mountainside. Cold air flows from within."
    .. " Moss-covered rocks frame the entrance, and you can hear water"
    .. " dripping somewhere in the darkness ahead. A path leads south, down"
    .. " to a village.",
    {north = "/rooms/narrow-passage", south = "/rooms/village-lane"},
    {{path = "/weapons/rusty-sword", class = "weapon", props = {
        name = "Rusty Short Sword",
        description = "A battered but serviceable short sword. Better than"
            .. " nothing. (wield sword)",
        damage = "1d6",
        weight = 2,
    }}}, 60)

room("/rooms/narrow-passage", CAVES, "Narrow Passage",
    "A tight passage barely wide enough for one person. Water drips from"
    .. " stalactites above, forming small pools on the uneven floor. The"
    .. " walls glisten with moisture. A deep growl comes from the north.",
    {
        south = "/rooms/cave-entrance",
        north = "/rooms/treasure-chamber",
        east = "/rooms/underground-pool",
    })

room("/rooms/treasure-chamber", CAVES, "Treasure Chamber",
    "A vast underground chamber. Gold coins and gems glitter in the dim"
    .. " light filtering through cracks above, all of it out of reach but"
    .. " for what lies on the floor.",
    {south = "/rooms/narrow-passage"},
    {{path = "/items/sapphire-necklace", class = "item", props = {
        name = "Sapphire Necklace",
        description = "A delicate silver chain holding a sapphire the size"
            .. " of a robin's egg.",
        value = 40,
        weight = 0.5,
    }}}, 300)

room("/rooms/underground-pool", CAVES, "Underground Pool",
    "A serene underground pool fed by a small waterfall. Bioluminescent"
    .. " fungi cast an eerie blue glow across the still water. Strange fish"
    .. " dart beneath the surface.",
    {west = "/rooms/narrow-passage"},
    {{path = "/items/glowing-mushroom", class = "item", count = 3, props = {
        name = "Glowing Mushroom",
        description = "A softly glowing blue mushroom. It pulses with an"
            .. " inner light. Someone in the village may pay for it.",
        value = 10,
        weight = 0.5,
    }}}, 120)

room("/rooms/village-lane", VILLAGE, "Village Lane",
    "A muddy lane between a few stone cottages. Smoke curls from the"
    .. " chimneys. A painted sign swings over the shop to the east, and the"
    .. " elder's hut stands to the west. The mountain looms to the north.",
    {
        north = "/rooms/cave-entrance",
        east = "/rooms/village-shop",
        west = "/rooms/elder-hut",
    })

room("/rooms/village-shop", VILLAGE, "Village Shop",
    "Shelves of jars, ropes and lanterns reach up to the beams. Behind the"
    .. " counter a slate shows today's prices. (list, buy potion,"
    .. " sell mushroom)",
    {west = "/rooms/village-lane"})

room("/rooms/elder-hut", VILLAGE, "Elder's Hut",
    "A low room that smells of herbs and wood smoke. An empty velvet"
    .. " cushion lies on a stand, as if something were missing from it."
    .. " (talk to elder)",
    {east = "/rooms/village-lane"})

---------------------------------------------------------------------------
-- Inhabitants
---------------------------------------------------------------------------

game.define_class("villager", {
    parent = "npc",
    properties = {
        fixed = {type = "boolean", default = true},
        peaceful = {type = "boolean", default = true},
    },
})

local keeper = make("/npcs/shopkeeper", "villager", "/rooms/village-shop", {
    name = "Shopkeeper",
    description = "A broad man with flour on his sleeves and a pencil behind"
        .. " his ear. (list, buy <thing>, sell <thing>)",
    code_hash = shopkeeper,
    reset_seconds = 300,
    goods = {
        {word = "potion", price = 10, class = "item",
            hint = "(use potion)",
            props = {
                name = "Healing Potion",
                description = "A vial of shimmering red liquid."
                    .. " (use potion)",
                heal_dice = "6d6+10",
                weight = 0.5,
                code_hash = potion,
            }},
        {word = "slayer", price = 30, class = "weapon",
            hint = "(wield slayer)",
            props = {
                name = "Troll Slayer Sword",
                description = "A legendary blade that glows with a faint"
                    .. " blue light near trolls. Runes of power are etched"
                    .. " along the blade. (wield slayer)",
                damage = "2d6+3",
                damage_type = "slashing",
                attack_bonus = 3,
                weight = 4,
            }},
    },
    wanted = {
        {word = "mushroom", name = "Glowing Mushroom", price = 10},
        {word = "necklace", name = "Sapphire Necklace", price = 40},
    },
})
assert(game.admin_grant_credits(keeper, 200),
    "run this as an admin of the universe")
for _, verb in ipairs({"list", "buy", "sell", "talk"}) do
    game.add_action(verb, keeper, verb)
end

local village_elder = make("/npcs/elder", "villager", "/rooms/elder-hut", {
    name = "Village Elder",
    description = "An old woman wrapped in a grey shawl. Her eyes are sharp"
        .. " and worried. (talk to elder)",
    code_hash = elder,
})
game.add_action("talk", village_elder, "talk")

make("/npcs/giant-bat", "npc", "/rooms/narrow-passage", {
    name = "Giant Bat",
    description = "A bat the size of a dog with razor-sharp fangs and"
        .. " leathery wings that span nearly six feet.",
    hp = 15,
    max_hp = 15,
    attack_bonus = 1,
    armor_class = 12,
    respawn_seconds = 120,
})

-- Attacks on sight, and carries the crown: no crown without a fight
local crown = {
    name = "Ancient Gold Crown",
    description = "A crown of pure gold studded with blood-red rubies. The"
        .. " village elder has been missing it.",
    weight = 2,
}
local troll = make("/npcs/cave-troll", "npc", "/rooms/treasure-chamber", {
    name = "Cave Troll",
    description = "A massive troll with mottled grey skin and beady red"
        .. " eyes. A gold crown sits askew on its head.",
    hp = 50,
    max_hp = 50,
    attack_bonus = 4,
    armor_class = 14,
    aggro = true,
    respawn_seconds = 300,
    stock = {{path = "/items/gold-crown", class = "item", props = crown}},
    reset_seconds = 300,
    code_hash = restock,
})

-- Stock everything now, rather than at the first reset
local function fill(place)
    local stock = game.get_object(place).metadata.stock
    for _, want in ipairs(stock) do
        for n = 1, want.count or 1 do
            local path = n == 1 and want.path or want.path .. "-" .. n
            make(path, want.class, place, want.props)
        end
    end
end
fill("/rooms/cave-entrance")
fill("/rooms/treasure-chamber")
fill("/rooms/underground-pool")
fill(troll)

return "Cave adventure created! Enter from: /rooms/cave-entrance"

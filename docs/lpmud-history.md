# LP-MUD background

Mudcroft borrows its programming model from LP-MUD. This page explains where
the ideas and the names come from.

## MUDs whose world is code

The first MUDs had their rules compiled in; builders supplied data. In 1989
Lars Pensjö released LPMud, which split the game in two:

- the **driver**, a C program with the network, the scheduler, the sandbox
  and the language runtime. It knows nothing about swords.
- the **mudlib**, everything else, written in **LPC**, a small
  object-oriented language with C syntax: rooms, creatures, commands,
  combat, and the rules about who may change what.

Players who finished the game could become **wizards** and write new areas in
LPC while the game was running. Other families of the time made the same move
differently: MOO with objects and verbs, MUCK with a Forth, MUSH with
macros. Diku kept its world as data, which made for fast games but not
programmable ones.

## How the ideas map

| LP-MUD | Mudcroft |
|--------|----------|
| Driver | `mudd` |
| Mudlib | The core library in `mudd/lib/`, plus each universe's own |
| LPC | Lua 5.4 |
| An object is a source file, with its path as name | An object is a database row with a path id; its code is stored by hash |
| `inherit "/std/room"` | Classes: `game.define_class` with a `parent` |
| `clone_object` | `game.clone_object` |
| `environment`, `all_inventory`, `present`, `move_object` | The same names under `game.` |
| Efuns (built into the driver) | The `game.*` functions |
| `init()` and `add_action` | The `on_init` hook and `game.add_action` |
| `heart_beat`, `call_out` | `game.set_heart_beat`, `game.call_out` |
| `reset()` | `on_reset`, every `reset_seconds` |
| Master object (security policy) | Levels, path grants and ownership, checked by the server |

## Where Mudcroft differs

- **State is in the database.** LP drivers kept objects in memory, and most
  lost them on reboot; DGD later made them persistent. In Mudcroft every
  change is saved as it happens.
- **Code runs as its owner.** LPC security rests on tracing the call stack.
  Here a handler has one identity, the owner of its object, and the player
  who set it off is only an argument.
- **Combat is in the server.** Mudlibs each wrote their own. Mudcroft has one
  engine that worlds configure and extend, or switch off.
- **Many worlds share a server**, isolated from each other.

## Further reading

- [LPMud](https://en.wikipedia.org/wiki/LPMud) and
  [LPC](https://en.wikipedia.org/wiki/LPC_(programming_language)) on
  Wikipedia
- [FluffOS](https://www.fluffos.info/) and
  [LDMud](https://www.ldmud.eu/), LP drivers still maintained today
- [DGD](https://github.com/dworkin/dgd), Dworkin's Game Driver

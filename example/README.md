# Press Pong

A Pong game written in [press](https://github.com/jason/press). The window, drawing and keyboard come from Python's
`pygame`, imported with `steal()`; the game logic is press.

```pressl
steal( pygame @ python )

def box(screen, r, g, b, x, y, w, h)(
  pygame.draw.rect(screen, tuple(r, g, b)@python, tuple(x, y, w, h)@python)@python
)

let(screen = window(), st = state(12)@python;
  ( seed(st), loop((alive_now()))( frame(screen, st) ), print("Press Pong closed")@python )
)
```

## Play

```bash
cd example
../target/release/rho build
./press
```

`W`/`S` or `Up`/`Down` move the left paddle; the right paddle is played by the computer. First to nothing in
particular - the score bars at the top just keep counting.

## What `rho build` does

1. scans `pressSRC/*.pressl` for `steal( lib @ language )` and records them in `rho.list`
2. installs each library into the global `~/.rho/<language>/` sandbox (`pip install --target ~/.rho/python pygame`), reusing it when it is already present
3. compiles the press sources to LLVM IR, emits objects in-process, builds the required backends (including `src/backends/python`), and links `press` with `ld.lld`

Foreign `...@python` calls run through the Python shim: one persistent `python3` child process per `press` invocation,
spoken to over a tagged binary protocol on a pair of pipes. A failing import or call is reported as an error value
instead of aborting the binary.

## How the game keeps its state

press bindings are single-assignment values, so the mutable game state lives in a bridge cell:

- `state(12)@python` creates a list of twelve numbers
- `get(st, i)@python` reads cell `i`
- `set(st, i, v)@python` writes it

The loop condition is a foreign call (`alive()@python`), which pumps pygame's event queue and returns `False` on
`QUIT`, so the press `loop` re-checks it every frame. Cell layout:

| index | meaning            | index | meaning               |
| ----- | ------------------ | ----- | --------------------- |
| 0     | left paddle y      | 5     | left score            |
| 1     | ball x             | 6     | right score           |
| 2     | ball y             | 7     | right paddle y        |
| 3     | ball vx            | 8     | paddle direction      |
| 4     | ball vy            | 9     | right paddle direction|

## Press syntax used here

- `steal( pygame @ python )` - declare the dependency, inside the parens.
- `func(args)@python` - call Python. A dotted name resolves inside the module (`pygame.draw.rect`); if the head is a
  press binding (`obj.method(x)@python`) that value is passed as the receiver.
- `(a, b, c)` - a block: run each expression in order, yield the last. Used for loop, `def` and `let` bodies.
- `if(cond)(then)else(other)`, `loop(cond)(body)`, `let(name = value; body)`, `def name(params)(body)`.
- `#` comments, and statements may span several lines while parens are open.

## Headless runs

CI has no display, so it sets:

```bash
SDL_VIDEODRIVER=dummy PRESS_PONG_LIMIT_MS=500 ./press
```

`PRESS_PONG_LIMIT_MS` caps how long `alive()` reports `True`, which ends the press loop. Set
`PRESS_BRIDGE_TRACE=1` to print every bridge call to stderr.

## Platforms

Linux is the supported platform in CI (`llc` + `gcc` + Python with a pygame wheel). macOS and Windows are not
supported.

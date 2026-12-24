# Windows tools and power

Prism finds Windows Settings pages, Windows tools, power commands and power plans by name. Enter on
an action runs it and hides the palette; Enter on a power plan makes it active. The power button in
the footer opens a menu with Lock, Sleep, Shut down and Restart.

## Sub-features

- `action-run`: `display` shows Display and Night light (Windows Settings); Enter runs Display.
- `power-plan`: `power` lists Balanced (active), High performance, Power saver; Down + Enter
  switches to High performance.
- `power-confirm`: Restart and Shut down found by search need a second press. Another selection or a new query cancels.
- `power-menu`: the footer power button opens the menu with Lock focused; Escape closes it.

## How to get to it (user POV)

- Open Prism and type a setting or tool name, or `power`.
- Click the power button at the right of the footer.

## Driving it with verify.py

Preconditions: `doctor: ready`; fixture `base`.

- **Action.** Run `run windows-action --expect 'execute_action:id=settings.display'
  --expect 'accept_intent:actionId=settings.display'`. `actions.png` shows Display and Night light.
- **Power plan.** Run `run power-plan-switch --expect 'set_power_plan:guid=8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c'`.
  `plans.png` shows the three plans with Balanced active.
- **Confirm.** Run `run restart-needs-two-presses --forbid execute_action` (`armed.png` shows "Press again to
  restart"), then `run restart-confirmed --expect 'execute_action:id=power.restart'`.
- **Power menu.** Run `run power-menu --forbid perform_power_action`. `power-menu-open.png` shows
  Lock, Sleep, Shut down, Restart over the footer. `power-menu-closed.png` shows no menu.

## Gotchas

- Never press Enter in the power menu outside parity: on the real app it locks, sleeps, shuts down
  or restarts the machine. In parity it only records `perform_power_action`.
- The fixture answers actions only for `display` and `lock`, and power plans only for `power`.

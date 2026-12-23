# Nightcap

Nightcap is a sleep timer that gradually dims the screen and lowers the volume, then puts the computer to sleep.

## Language

**Fade**:
The gradual change of brightness or volume from its original level to the target level before the timer ends.
_Avoid_: Ramp, transition

**Original level**:
The brightness or volume captured when a fade begins, which a restore returns to.
_Avoid_: Baseline, saved level

**Restore**:
Returning brightness and volume to their original levels after a cancel or wake.
_Avoid_: Reset, undo

**Restore retry**:
Trying a failed restore again every few seconds while its original level is kept, until it succeeds or the attempts run out and the restore is abandoned.
_Avoid_: Backoff, retry loop

**Captured display**:
A display whose original level was read when a fade began and that takes part in that fade.
_Avoid_: Monitor, screen, panel

**Display group**:
All captured displays of one fade, faded and restored together while each keeps its own proportion.
_Avoid_: Display set, monitor list

**Dimming method**:
How the screen is dimmed right now: native brightness, the overlay, or unavailable when neither works.
_Avoid_: Dim mode, backend

**Overlay**:
A click-through black window over the screen that dims it when native brightness cannot.
_Avoid_: Dimmer, shade

**Preferences**:
The choices a person keeps between launches: each fade, the end action, restore, the menu bar time, update checks, and the last timer length. They are edited in the Settings window and the main window.
_Avoid_: Config, options

**Capability**:
Something this machine can or cannot do, such as hibernate, checked once at startup. Preferences never ask for an action the machine lacks.
_Avoid_: Support flag, feature

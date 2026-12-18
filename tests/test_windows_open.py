"""`open "Name"` on Windows: offered only to a client that can (capability
`open`, Drive mode), and a name it cannot find lets the planner try again."""

from freefall.brain.prompt import _WINDOWS_START_LINE, WINDOWS_OPEN_COMMAND_LINE, system_prompt
from freefall.server.dispatch import RECOVERY_HINTS, recoverable


def test_windows_lists_open_only_when_the_client_can():
    plain = system_prompt("px", platform="windows")
    assert _WINDOWS_START_LINE in plain and WINDOWS_OPEN_COMMAND_LINE not in plain
    can = system_prompt("px", platform="windows", can_open=True)
    assert WINDOWS_OPEN_COMMAND_LINE in can and _WINDOWS_START_LINE not in can
    assert 'open "Discord"' in can
    # Guide mode never acts, and other systems keep their own wording.
    assert WINDOWS_OPEN_COMMAND_LINE not in system_prompt("px", platform="windows", guide=True, can_open=True)
    assert WINDOWS_OPEN_COMMAND_LINE not in system_prompt("px", platform="macos", can_open=True)
    assert WINDOWS_OPEN_COMMAND_LINE not in system_prompt("px", platform="linux", can_open=True)


def test_an_open_that_found_nothing_recovers_in_drive_and_nothing_else_does():
    assert recoverable("open_not_found: no app named Discord", "drive") == RECOVERY_HINTS["open_not_found"]
    for error in ("no_target_app", "off_target_app", "element_disabled: Save", "background_focus: x", "bad_command"):
        assert recoverable(error, "drive") is None
    assert recoverable(None, "drive") is None

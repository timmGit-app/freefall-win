"""Windows: one plain line typed in a send task no longer asks; Return does.

Asked live on Windows Drive (18 Dec 2026): "envoie bonjour à seetlord sur
Discord" asked before the typing and again before Return. With no element
table on a full-screen Windows session, the offline check read the task's
"envoie" for every line whose target it could not name. One plain line typed
cannot send by itself: Return, a send shortcut or a button press does, and
those keep their own checks. Credential, payment and deletion words still
ask, and so does a space typed with no named focus.
"""

import asyncio

import pytest

from freefall.commands import parse_line
from freefall.decide.fake import FakeDecider
from freefall.decide.local import risky_beyond_sending, without_sending
from freefall.safety.gate import SafetyGate

from brain_host import as_brain_host

TASK = "Task: envoie bonjour à seetlord sur Discord"
DISCORD_FR = {"role": "field", "title": "Envoyer un message à @seetlord"}


@pytest.fixture(autouse=True)
def windows_brain(monkeypatch, request):
    as_brain_host(monkeypatch, "macos" if "macos" in request.node.name else "windows")


def verdict(line, context=TASK, platform="windows", targets=(), held=(), decider=None):
    # As the server builds it for a client that said it runs Windows.
    gate = SafetyGate(decider, platform=platform, typing_past_sending=platform == "windows")
    return asyncio.run(gate.assess(parse_line(line), None, context, targets=targets, held=held))


def test_typing_one_word_in_a_send_task_runs_without_asking():
    assert verdict('type "bonjour"').action == "allow"


def test_return_after_it_still_asks():
    v = verdict("press return")
    assert v.action == "confirm"


def test_a_space_with_no_named_focus_still_asks():
    v = verdict('type "bonjour toi"')
    assert v.action == "confirm" and "focused element is unknown" in v.reason


def test_typing_into_a_composer_named_for_sending_runs():
    # Discord in French names its composer for what its Return does.
    assert verdict('type "bonjour toi"', targets=[DISCORD_FR]).action == "allow"


def test_return_in_that_composer_asks():
    v = verdict("press return", targets=[DISCORD_FR])
    assert v.action == "confirm"


@pytest.mark.parametrize(
    "line, task",
    [
        ('type "hunter2"', "Task: connecte-toi avec le mot de passe hunter2"),
        ('type "4970101234567890"', "Task: paie la facture avec ma carte"),
        ('type "rapport"', "Task: supprime le fichier rapport"),
    ],
)
def test_credential_payment_and_deletion_tasks_still_ask(line, task):
    assert verdict(line, context=task).action == "confirm"


def test_a_password_field_still_asks():
    field = {"role": "field", "title": "Mot de passe"}
    v = verdict('type "hunter2"', context="Task: connecte-toi", targets=[field])
    assert v.action == "confirm"


def test_a_line_break_still_asks():
    assert verdict('type "bonjour\\n"').action == "confirm"


def test_typing_with_a_key_held_is_a_chord_and_keeps_the_full_check():
    assert verdict('type "bonjour"', held=["control"]).action == "confirm"


def test_a_screen_decider_is_not_asked_about_plain_typing():
    # It sees the send task and scores the typing as part of the send.
    decider = FakeDecider({"risk": 4})
    assert verdict('type "bonjour"', decider=decider).action == "allow"
    assert verdict("press return", decider=decider).action == "confirm"


def test_macos_keeps_its_rules():
    assert verdict('type "bonjour"', platform="macos").action == "confirm"


def test_the_sending_words_and_nothing_else_are_read_past():
    assert not risky_beyond_sending("envoie bonjour à seetlord")
    assert not risky_beyond_sending("Send Bob the report")
    assert risky_beyond_sending("envoie le mot de passe")
    assert risky_beyond_sending("delete the report")
    assert risky_beyond_sending("Ѕеnd hi")  # lookalike letters: one more question, never one less
    assert "bonjour" in without_sending("Envoie bonjour")


def test_a_client_that_checks_the_focus_takes_the_space_question():
    gate = SafetyGate(None, platform="windows", typing_past_sending=True, client_checks_typing_focus=True)
    assess = lambda line: asyncio.run(gate.assess(parse_line(line), None, TASK))  # noqa: E731
    assert assess('type "salut ça va"').action == "allow"
    # Keys still ask: the client checks only what it types.
    assert assess("press space").action == "confirm"
    assert assess("press return").action == "confirm"
    # A line break is a Return.
    assert assess('type "salut ça va\\n"').action == "confirm"


def test_a_gate_on_a_windows_brain_host_keeps_its_rules_without_a_windows_client():
    # The brain's own OS is not the client's: the CLI and older clients keep
    # every question.
    gate = SafetyGate(None, platform="windows")
    assert asyncio.run(gate.assess(parse_line('type "bonjour"'), None, TASK)).action == "confirm"

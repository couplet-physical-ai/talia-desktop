from __future__ import annotations

import pytest

from talia_transcribe.backends.nemo import parse_turn, parse_words
from talia_transcribe.merge import Turn, Word, assign_speakers, limit_speakers, merge_words
from talia_transcribe.transcript import Segment, format_text


def words(*specs: tuple[float, float, str]) -> list[Word]:
    return [Word(s, e, t) for s, e, t in specs]


def test_two_speakers_alternating():
    ws = words((0.1, 0.4, "Hello"), (0.5, 0.9, "there."), (1.2, 1.5, "Hi"), (1.6, 2.0, "back."), (2.3, 2.6, "Okay."))
    turns = [Turn(0.0, 1.0, "speaker_1"), Turn(1.1, 2.1, "speaker_0"), Turn(2.2, 3.0, "speaker_1")]
    segs = merge_words(ws, turns)
    # Relabelled by first appearance: speaker_1 talks first so becomes SPEAKER_0.
    assert segs == [
        Segment(0.1, 0.9, "SPEAKER_0", "Hello there."),
        Segment(1.2, 2.0, "SPEAKER_1", "Hi back."),
        Segment(2.3, 2.6, "SPEAKER_0", "Okay."),
    ]


def test_word_straddling_boundary_goes_to_larger_overlap():
    ws = words((0.8, 1.4, "straddle"))
    turns = [Turn(0.0, 1.0, "a"), Turn(1.0, 3.0, "b")]
    assert assign_speakers(ws, turns) == ["b"]


def test_overlapping_turns_pick_max_overlap_then_earliest():
    turns = [Turn(0.0, 5.0, "a"), Turn(2.0, 3.0, "b")]
    assert assign_speakers(words((2.2, 2.8, "x")), turns) == ["a"]  # tie -> earlier turn
    turns = [Turn(0.0, 2.5, "a"), Turn(2.0, 4.0, "b")]
    assert assign_speakers(words((2.2, 2.9, "x")), turns) == ["b"]


def test_word_in_diarization_gap_goes_to_nearest_turn():
    turns = [Turn(0.0, 1.0, "a"), Turn(5.0, 6.0, "b")]
    assert assign_speakers(words((1.2, 1.4, "near_a"), (4.5, 4.8, "near_b")), turns) == ["a", "b"]


def test_long_earlier_turn_still_found():
    # A long turn starting well before many short ones must still be considered.
    turns = [Turn(0.0, 100.0, "long")] + [Turn(float(i), i + 0.1, "short") for i in range(1, 90)]
    assert assign_speakers(words((50.3, 50.6, "x")), turns) == ["long"]


def test_no_turns_single_speaker():
    segs = merge_words(words((0.0, 0.5, "just"), (0.6, 1.0, "me")), [])
    assert segs == [Segment(0.0, 1.0, "SPEAKER_0", "just me")]


def test_splits_on_long_pause_and_max_length():
    ws = words((0.0, 0.5, "one"), (3.0, 3.5, "two"))
    assert len(merge_words(ws, [], max_gap=1.5)) == 2
    many = [Word(i * 1.0, i * 1.0 + 0.5, f"w{i}") for i in range(70)]
    segs = merge_words(many, [], max_segment_s=30.0)
    assert len(segs) == 3 and all(s.end - s.start <= 30.0 for s in segs)
    assert " ".join(s.text for s in segs) == " ".join(w.text for w in many)


def test_unsorted_and_blank_words():
    ws = words((1.0, 1.2, "b"), (0.0, 0.2, "a"), (0.5, 0.6, "  "))
    assert merge_words(ws, [])[0].text == "a b"
    assert merge_words([], [Turn(0, 1, "a")]) == []


def test_limit_speakers_keeps_most_talkative():
    turns = [Turn(0, 10, "a"), Turn(10, 11, "c"), Turn(11, 20, "b"), Turn(20, 21, "c")]
    assert {t.speaker for t in limit_speakers(turns, 2)} == {"a", "b"}
    assert limit_speakers(turns, 3) == turns
    ws = words((10.2, 10.5, "x"))
    assert assign_speakers(ws, limit_speakers(turns, 2)) == ["a"]


def test_format_text():
    one = [Segment(0, 1, "SPEAKER_0", "Hello."), Segment(1, 2, "SPEAKER_0", "World.")]
    assert format_text(one, ["SPEAKER_0"]) == "Hello. World."
    two = one + [Segment(2, 3, "SPEAKER_1", "Hi."), Segment(3, 4, "SPEAKER_0", "Bye.")]
    assert format_text(two, ["SPEAKER_0", "SPEAKER_1"]) == (
        "SPEAKER_0: Hello. World.\nSPEAKER_1: Hi.\nSPEAKER_0: Bye.\n"
    )


@pytest.mark.parametrize(
    "item,expected",
    [
        ("0.240 4.320 speaker_0", Turn(0.24, 4.32, "speaker_0")),
        ("1.5, 2.5, speaker_3", Turn(1.5, 2.5, "speaker_3")),
        ([3.0, 4.0, 1], Turn(3.0, 4.0, "speaker_1")),
    ],
)
def test_parse_turn(item, expected):
    assert parse_turn(item) == expected


def test_parse_words():
    entries = [
        {"word": "Hello", "start": 0.08, "end": 0.4, "start_offset": 1, "end_offset": 5},
        {"word": "", "start": 0.5, "end": 0.6},
        {"word": "world.", "start_offset": 10, "end_offset": 15},
    ]
    assert parse_words(entries) == [Word(0.08, 0.4, "Hello"), Word(0.8, pytest.approx(1.2), "world.")]

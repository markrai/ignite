' Off-device checks of IgniteTvScene.brs key handling, run by check_brightscript.py with the pinned
' @rokucommunity/brs interpreter. Prints "ok <name>" or "FAIL <name>", then "DONE <failures>".

sub main()
    m.failures = 0
    ' Baseline sender (no nav1): page keys only; OK toggles the overlay; BACK leaves the app.
    for each key in ["left", "right", "rewind", "fastforward"]
        expect("baseline " + key, keyAction(key, true, false, true), "send:" + key)
        expect("nav1 " + key, keyAction(key, true, true, true), "send:" + key)
        expect("inactive " + key, keyAction(key, true, false, false), "consume")
    end for
    expect("baseline back leaves", keyAction("back", true, false, true), "pass")
    expect("baseline back release leaves", keyAction("back", false, false, true), "pass")
    expect("baseline ok overlay", keyAction("OK", true, false, true), "overlay")
    expect("baseline up consumed", keyAction("up", true, false, true), "consume")
    expect("baseline down consumed", keyAction("down", true, false, true), "consume")
    expect("baseline options consumed", keyAction("options", true, false, true), "consume")
    ' nav1 sender: UP, DOWN, OK, BACK go to the Kindle; OPTIONS toggles the overlay.
    expect("nav1 up", keyAction("up", true, true, true), "send:up")
    expect("nav1 down", keyAction("down", true, true, true), "send:down")
    expect("nav1 ok", keyAction("OK", true, true, true), "send:ok")
    expect("nav1 back stays in app", keyAction("back", true, true, true), "send:back")
    expect("nav1 back release consumed", keyAction("back", false, true, true), "consume")
    expect("nav1 options overlay", keyAction("options", true, true, true), "overlay")
    expect("nav1 play consumed", keyAction("play", true, true, true), "consume")
    expect("release never sends", keyAction("left", false, true, true), "consume")
    ' Forget all Kindles (FT.4D RC): only while idle with pairings, and only after OK.
    expect("forget asks on options", forgetAction("options", true, true, false, 2), "ask")
    expect("forget needs pairings", forgetAction("options", true, true, false, 0), "none")
    expect("forget never while casting", forgetAction("options", true, false, false, 2), "none")
    expect("forget leaves other keys alone", forgetAction("OK", true, true, false, 2), "none")
    expect("forget confirms on ok", forgetAction("OK", true, true, true, 2), "confirm")
    expect("forget cancels on back", forgetAction("back", true, true, true, 2), "cancel")
    expect("forget swallows other keys", forgetAction("left", true, true, true, 2), "consume")
    expect("forget swallows releases", forgetAction("OK", false, true, true, 2), "consume")
    expect("forget cancels when a Kindle connects", forgetAction("OK", true, false, true, 2), "cancel")
    print "DONE " + Str(m.failures).Trim()
end sub

sub expect(name as String, actual as String, wanted as String)
    if actual = wanted
        print "ok " + name
    else
        m.failures = m.failures + 1
        print "FAIL " + name + ": " + actual
    end if
end sub

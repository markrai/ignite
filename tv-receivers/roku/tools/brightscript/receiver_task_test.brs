' Off-device checks of ReceiverTask.brs logic, run by check_brightscript.py with the pinned
' @rokucommunity/brs interpreter. Prints "ok <name>" or "FAIL <name>", then "DONE <failures>".

sub main()
    m.failures = 0
    ' caps negotiation (PROTOCOL.md Capabilities)
    expect("caps missing is baseline", namesNav1(invalid), false)
    expect("caps naming nav1", namesNav1(ParseJson("[""nav1""]")), true)
    expect("caps with unknown names only", namesNav1(ParseJson("[""zoom9"",""x""]")), false)
    expect("caps with unknown and nav1", namesNav1(ParseJson("[""zoom9"",""nav1""]")), true)
    expect("caps empty", namesNav1(ParseJson("[]")), false)
    expect("caps not an array", namesNav1("nav1"), invalid)
    expect("caps object", namesNav1(ParseJson("{""nav1"":true}")), invalid)
    expect("caps non-text entry", namesNav1(ParseJson("[""nav1"",3]")), invalid)
    expect("caps empty name", namesNav1(ParseJson("[""""]")), invalid)
    expect("caps name too long", namesNav1(ParseJson("[""abcdefghijklmnopq""]")), invalid)
    expect("caps eight entries", namesNav1(ParseJson("[""a"",""b"",""c"",""d"",""e"",""f"",""g"",""nav1""]")), true)
    expect("caps nine entries", namesNav1(ParseJson("[""a"",""b"",""c"",""d"",""e"",""f"",""g"",""h"",""nav1""]")), invalid)

    ' key forwarding
    for each key in ["left", "right", "rewind", "fastforward"]
        expect("page key " + key + " baseline", forwardableKey(key, false), true)
        expect("page key " + key + " nav1", forwardableKey(key, true), true)
    end for
    for each key in ["up", "down", "ok", "back"]
        expect("nav key " + key + " withheld from baseline", forwardableKey(key, false), false)
        expect("nav key " + key + " to nav1", forwardableKey(key, true), true)
    end for
    for each key in ["home", "OK", "options", "play", "replay", "info", ""]
        expect("key " + key + " never forwarded", forwardableKey(key, true), false)
    end for
    print "DONE " + Str(m.failures).Trim()
end sub

sub expect(name as String, actual as Dynamic, wanted as Dynamic)
    same = false
    if actual = invalid or wanted = invalid
        same = actual = invalid and wanted = invalid
    else
        same = actual = wanted
    end if
    if same
        print "ok " + name
    else
        m.failures = m.failures + 1
        print "FAIL " + name
    end if
end sub

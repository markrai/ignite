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

    ' IGTV/2 tokens and bound offers (PROTOCOL.md vectors' inputs, shared with test_igtv.py)
    expect("caps list kept", senderCaps(ParseJson("[""zoom9"",""nav1""]")).Count(), 2)
    expect("caps missing is empty", senderCaps(invalid).Count(), 0)
    expect("caps upper case refused", senderCaps(ParseJson("[""NAV1""]")), invalid)
    expect("caps comma refused", senderCaps(ParseJson("[""a,b""]")), invalid)
    expect("caps bar refused", senderCaps(ParseJson("[""a|b""]")), invalid)
    expect("caps leading dot refused", senderCaps(ParseJson("["".a""]")), invalid)
    expect("token punctuation", isToken("v1.2_x-y"), true)
    expect("receiver offer", receiverOffer(), "proto=2;max_width=1920;max_height=1080;max_body=4194304;formats=jpeg,png;caps=nav1")
    expect("sender offer sorted", senderOffer(["nav1", "a"]), "caps=a,nav1")
    expect("sender offer empty", senderOffer([]), "caps=")
    m.receiverId = "000102030405060708090a0b0c0d0e0f"
    conn = {
        sender: "101112131415161718191a1b1c1d1e1f", nonce: "202122232425262728292a2b2c2d2e2f",
        senderNonce: "303132333435363738393a3b3c3d3e3f", caps: ["nav1"], session: "abababababababababababababababab"
    }
    ctx = "000102030405060708090a0b0c0d0e0f|101112131415161718191a1b1c1d1e1f|202122232425262728292a2b2c2d2e2f|303132333435363738393a3b3c3d3e3f"
    bound = ctx + "|proto=2;max_width=1920;max_height=1080;max_body=4194304;formats=jpeg,png;caps=nav1|caps=nav1"
    expect("auth input", macInput("auth", conn), "IGTV2|auth|" + bound)
    expect("pair input", macInput("pair", conn), "IGTV2|pair|" + bound)
    expect("welcome input", macInput("welcome", conn), "IGTV2|welcome|" + bound + "|abababababababababababababababab")
    expect("key input keeps IGTV1", macInput("key", conn), "IGTV1|key|" + ctx)
    conn.caps = []
    expect("stripped caps change the input", macInput("auth", conn) = "IGTV2|auth|" + bound, false)
    ' revocation
    expect("bye forgotten revokes", revokes("forgotten"), true)
    expect("bye stopped keeps", revokes("stopped"), false)
    expect("bye without reason keeps", revokes(invalid), false)
    expect("bye non-text keeps", revokes(1), false)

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

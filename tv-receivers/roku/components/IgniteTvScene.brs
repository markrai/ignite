' Ignite TV scene: shows what the receiver task publishes and returns remote keys to it.
'
' LEFT, RIGHT, REWIND and FAST FORWARD go to the Kindle, which decides what they mean (reading
' direction included) and answers with the new page. With a nav1 sender (FT.4D.2a) UP, DOWN, OK
' and BACK go to the Kindle too, which navigates Ignite itself; the overlay then moves to the
' OPTIONS (*) key, and HOME (always the Roku's) leaves the app. Otherwise OK shows or hides the
' overlay and BACK leaves the app normally. Nothing on the TV changes the document.
'
' While no Kindle is connected, OPTIONS (*) offers "Forget all Kindles" (FT.4D RC): OK confirms,
' BACK cancels. Every Kindle then needs a new pairing code to cast again.

sub init()
    m.page = m.top.FindNode("page")
    m.waiting = m.top.FindNode("waiting")
    m.instruction = m.top.FindNode("instruction")
    m.code = m.top.FindNode("code")
    m.details = m.top.FindNode("details")
    m.overlay = m.top.FindNode("overlay")
    m.overlayTitle = m.top.FindNode("overlayTitle")
    m.overlayPage = m.top.FindNode("overlayPage")
    m.overlayHint = m.top.FindNode("overlayHint")
    m.keepAwake = m.top.FindNode("keepAwake")
    m.receiver = m.top.FindNode("receiver")
    m.status = {state: "starting", name: "", address: "", id: "", code: "", sender: "", message: "", nav1: false, paired: 0}
    m.confirmForget = false
    m.current = invalid
    m.pending = invalid
    m.shownSeq = 0
    m.keySerial = 0
    m.page.ObserveField("loadStatus", "onLoadStatus")
    m.receiver.ObserveField("status", "onStatus")
    m.receiver.ObserveField("page", "onPage")
    m.top.SetFocus(true)
    render()
    m.receiver.control = "RUN"
end sub

sub onStatus()
    m.status = m.receiver.status
    render()
end sub

sub onPage()
    page = m.receiver.page
    if page = invalid or page.uri = invalid or page.uri = ""
        ' The session ended or the sender cleared the page: never leave stale content.
        m.current = invalid
        m.pending = invalid
        m.shownSeq = 0
        m.page.uri = ""
        m.page.visible = false
        m.overlay.visible = false
        render()
        return
    end if
    m.pending = page
    m.page.uri = page.uri
end sub

sub onLoadStatus()
    state = m.page.loadStatus
    if m.pending = invalid then return
    if state = "ready"
        m.current = m.pending
        m.pending = invalid
        m.shownSeq = m.current.seq
        m.page.visible = true
        m.receiver.shown = m.current.seq
        render()
    else if state = "failed"
        seq = m.pending.seq
        m.pending = invalid
        m.receiver.failed = seq
    end if
end sub

sub render()
    sharing = m.current <> invalid and m.status.state = "active"
    m.waiting.visible = not sharing
    m.page.visible = sharing
    if not sharing then m.overlay.visible = false
    setKeepAwake(sharing)
    m.code.text = ""
    state = m.status.state
    if state = "pairing"
        m.instruction.text = "To show pages from " + m.status.sender + ", enter this code on the Kindle:"
        m.code.text = m.status.code
    else if state = "active"
        m.instruction.text = "Connected to " + m.status.sender + ". Open a book or notebook on the Kindle."
        if m.status.message <> "" then m.instruction.text = m.status.message + ". Open a book or notebook on the Kindle."
    else if state = "error"
        m.instruction.text = m.status.message
    else if state = "idle" and m.confirmForget
        m.instruction.text = "Forget all paired Kindles? Each one will need a new code to cast to this TV.   OK forget   BACK cancel"
    else if state = "idle"
        m.instruction.text = "On your Kindle, open a book or notebook in Ignite and choose this TV."
    else
        m.instruction.text = "Starting..."
    end if
    if state <> "idle" then m.confirmForget = false
    if m.status.name <> ""
        m.details.text = m.status.name + "   " + m.status.address + "   ID " + m.status.id
        if state = "idle" and pairedSenders() > 0
            m.details.text = m.details.text + "   " + Str(pairedSenders()).Trim() + " paired   * forget"
        end if
    end if
    if m.current <> invalid
        m.overlayTitle.text = m.current.title
        m.overlayPage.text = "Page " + Str(m.current.page + 1).Trim() + " of " + Str(m.current.total).Trim()
        if remoteNavigation()
            if m.current.direction = "rtl"
                m.overlayHint.text = "Right to left   LEFT next   RIGHT previous   BACK on Kindle   * hide   HOME exit"
            else
                m.overlayHint.text = "RIGHT next   LEFT previous   BACK on Kindle   * hide   HOME exit"
            end if
        else if m.current.direction = "rtl"
            m.overlayHint.text = "Right to left   LEFT next   RIGHT previous   OK hide   BACK exit"
        else
            m.overlayHint.text = "RIGHT next   LEFT previous   OK hide   BACK exit"
        end if
    end if
end sub

sub setKeepAwake(active as Boolean)
    if m.keepAwake.disableScreenSaver <> active then m.keepAwake.disableScreenSaver = active
end sub

' True while a nav1 sender is connected: UP, DOWN, OK and BACK belong to the Kindle.
function remoteNavigation() as Boolean
    return m.status.state = "active" and m.status.nav1 = true
end function

sub sendKey(key as String)
    m.keySerial = m.keySerial + 1
    m.receiver.keyPress = key + ":" + Str(m.keySerial).Trim() + ":" + Str(m.shownSeq).Trim()
end sub

function onKeyEvent(key as String, press as Boolean) as Boolean
    forget = forgetAction(key, press, m.status.state = "idle", m.confirmForget, pairedSenders())
    if forget <> "none"
        if forget = "ask"
            m.confirmForget = true
        else if forget = "confirm"
            m.confirmForget = false
            m.receiver.forgetAll = true
        else if forget = "cancel"
            m.confirmForget = false
        end if
        render()
        return true
    end if
    action = keyAction(key, press, remoteNavigation(), m.status.state = "active")
    if action = "pass" then return false
    if Left(action, 5) = "send:"
        sendKey(Mid(action, 6))
    else if action = "overlay"
        if m.current <> invalid then m.overlay.visible = not m.overlay.visible
    end if
    return true
end function

function pairedSenders() as Integer
    paired = m.status.Lookup("paired")
    if paired = invalid then return 0
    return paired
end function

' "Forget all Kindles" on the waiting screen: "ask" (OPTIONS while idle with pairings), then
' "confirm" (OK) or "cancel" (BACK, or idle ending); "none" leaves the key to keyAction. While
' confirming every other key is swallowed ("consume"). Pure, checked by scene_test.brs.
function forgetAction(key as String, press as Boolean, idle as Boolean, confirming as Boolean, paired as Integer) as String
    if confirming
        if not idle then return "cancel"
        if not press then return "consume"
        if key = "OK" then return "confirm"
        if key = "back" then return "cancel"
        return "consume"
    end if
    if press and idle and key = "options" and paired > 0 then return "ask"
    return "none"
end function

' What a remote key does: "pass" (Roku OS handles it), "consume", "overlay" or "send:<key>" (to
' the Kindle). Pure, so tools/brightscript/scene_test.brs can check it off the device. Page keys
' go to any active sender; with a nav1 sender UP, DOWN, OK and BACK go too and OPTIONS toggles the
' overlay. Without one, BACK leaves the app as before and OK toggles the overlay. HOME never
' reaches the channel.
function keyAction(key as String, press as Boolean, nav as Boolean, active as Boolean) as String
    if key = "back" and not nav then return "pass"
    if not press then return "consume"
    if key = "left" or key = "right" or key = "rewind" or key = "fastforward"
        if active then return "send:" + key
        return "consume"
    end if
    if nav
        if key = "up" or key = "down" or key = "back" then return "send:" + key
        if key = "OK" then return "send:ok"
        if key = "options" then return "overlay"
        return "consume"
    end if
    if key = "OK" then return "overlay"
    return "consume"
end function

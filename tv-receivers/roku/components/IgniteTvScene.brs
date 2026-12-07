' Ignite TV scene: shows what the receiver task publishes and returns remote keys to it.
'
' LEFT, RIGHT, REWIND and FAST FORWARD go to the Kindle, which decides what they mean (reading
' direction included) and answers with the new page. OK shows or hides the overlay. BACK leaves
' the app normally. Nothing on the TV changes the document.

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
    m.status = {state: "starting", name: "", address: "", id: "", code: "", sender: "", message: ""}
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
    else if state = "idle"
        m.instruction.text = "On your Kindle, open a book or notebook in Ignite and choose this TV."
    else
        m.instruction.text = "Starting..."
    end if
    if m.status.name <> ""
        m.details.text = m.status.name + "   " + m.status.address + "   ID " + m.status.id
    end if
    if m.current <> invalid
        m.overlayTitle.text = m.current.title
        m.overlayPage.text = "Page " + Str(m.current.page + 1).Trim() + " of " + Str(m.current.total).Trim()
        if m.current.direction = "rtl"
            m.overlayHint.text = "Right to left   LEFT next   RIGHT previous   OK hide   BACK exit"
        else
            m.overlayHint.text = "RIGHT next   LEFT previous   OK hide   BACK exit"
        end if
    end if
end sub

sub setKeepAwake(active as Boolean)
    if m.keepAwake.disableScreenSaver <> active then m.keepAwake.disableScreenSaver = active
end sub

function onKeyEvent(key as String, press as Boolean) as Boolean
    if key = "back" then return false
    if not press then return true
    if key = "OK"
        if m.current <> invalid then m.overlay.visible = not m.overlay.visible
        return true
    end if
    if key = "left" or key = "right" or key = "rewind" or key = "fastforward"
        if m.status.state = "active"
            m.keySerial = m.keySerial + 1
            m.receiver.keyPress = key + ":" + Str(m.keySerial).Trim() + ":" + Str(m.shownSeq).Trim()
        end if
        return true
    end if
    return true
end function

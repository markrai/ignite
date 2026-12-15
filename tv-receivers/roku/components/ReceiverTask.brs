' Ignite TV receiver task: IGTV/1 frames with the IGTV/2 handshake (PROTOCOL.md) on TCP 8790,
' with the nav1 capability (FT.4D.2a): when the sender also names nav1, UP, DOWN, OK and BACK go
' to it too. IGTV/2 (FT.4D RC) binds what both sides offered into every handshake MAC, and a
' paired sender can revoke its own pairing (BYE "forgotten"); "Forget all Kindles" clears them.
'
' One task thread owns the listening socket and every connection. It authenticates senders
' (pairing with a code shown on the TV), verifies every session frame, stores the current page
' image under tmp:/ and tells the scene what to show. Remote keys come back from the scene and are
' sent to the sender, which decides what they mean. Nothing here changes a document.

sub init()
    m.top.functionName = "runReceiver"
end sub

' ---------------------------------------------------------------------------------- constants

function igtvPort() as Integer
    return 8790
end function

function maxHeader() as Integer
    return 4096
end function

function maxBody() as Integer
    return 4194304
end function

function maxConnections() as Integer
    return 3
end function

function maxSenders() as Integer
    return 8
end function

' ---------------------------------------------------------------------------------- main loop

sub runReceiver()
    m.port = CreateObject("roMessagePort")
    m.top.ObserveField("keyPress", m.port)
    m.top.ObserveField("shown", m.port)
    m.top.ObserveField("failed", m.port)
    m.top.ObserveField("quit", m.port)
    m.top.ObserveField("forgetAll", m.port)
    m.clock = CreateObject("roTimespan")
    m.clock.Mark()
    m.device = CreateObject("roDeviceInfo")
    m.files = CreateObject("roFileSystem")
    m.registry = CreateObject("roRegistrySection", "ignite_tv")
    m.receiverId = loadReceiverId()
    m.name = receiverName()
    m.conns = {}
    m.active = invalid
    m.keyWindowStart = 0
    m.keyWindowCount = 0
    m.stored = []
    removeStoredPages()

    m.listener = CreateObject("roStreamSocket")
    address = CreateObject("roSocketAddress")
    address.SetPort(igtvPort())
    m.listener.SetAddress(address)
    m.listener.SetMessagePort(m.port)
    m.listener.NotifyReadable(true)
    if not m.listener.Listen(4)
        publishStatus("error", "The receiver could not open TCP port 8790.")
        return
    end if
    publishIdle()

    while true
        message = wait(1000, m.port)
        if type(message) = "roSocketEvent"
            id = message.GetSocketID()
            if id = m.listener.GetID()
                acceptConnection()
            else
                conn = m.conns.Lookup(Str(id).Trim())
                if conn <> invalid then serviceConnection(conn)
            end if
        else if type(message) = "roSGNodeEvent"
            field = message.GetField()
            if field = "quit"
                exit while
            else if field = "keyPress"
                forwardKey(message.GetData())
            else if field = "shown"
                reportShown(message.GetData())
            else if field = "failed"
                if m.active <> invalid then endConnection(m.active, "protocol", "The page could not be shown.")
            else if field = "forgetAll"
                ' Only offered while no Kindle is connected; a pairing in progress is ended too.
                if message.GetData() = true and m.active = invalid
                    for each id in m.conns.Keys()
                        endConnection(m.conns[id], "unpaired", "This TV forgot its Kindles.")
                    end for
                    forgetSenders("")
                    publishIdle()
                end if
            end if
        end if
        checkTimers()
    end while

    for each id in m.conns.Keys()
        conn = m.conns[id]
        if conn.phase = "active" then sendFrame(conn, 10, {reason: "receiver closed"})
        closeConnection(conn)
    end for
    m.listener.Close()
    removeStoredPages()
end sub

function now() as Integer
    return m.clock.TotalMilliseconds()
end function

' ---------------------------------------------------------------------------------- identity

function randomHex() as String
    return LCase(m.device.GetRandomUUID().Replace("-", ""))
end function

function loadReceiverId() as String
    id = m.registry.Read("receiver_id")
    if Len(id) = 32 and isHex(id) then return id
    id = randomHex()
    m.registry.Write("receiver_id", id)
    m.registry.Flush()
    return id
end function

function receiverName() as String
    name = asciiText(m.device.GetFriendlyName(), 48)
    if name = "" then name = "Roku"
    return "Ignite TV - " + name
end function

function asciiText(value as Dynamic, limit as Integer) as String
    if type(value) <> "String" and type(value) <> "roString" then return ""
    out = ""
    for i = 1 to Len(value)
        c = Mid(value, i, 1)
        code = Asc(c)
        if code >= 32 and code < 127 then out = out + c
        if Len(out) >= limit then exit for
    end for
    return out
end function

function isHex(value as String) as Boolean
    for i = 1 to Len(value)
        c = Mid(value, i, 1)
        if Instr(1, "0123456789abcdef", c) = 0 then return false
    end for
    return true
end function

function isHexField(value as Dynamic, size as Integer) as Boolean
    if type(value) <> "String" and type(value) <> "roString" then return false
    return Len(value) = size and isHex(value)
end function

function lanAddress() as String
    addresses = m.device.GetIPAddrs()
    for each name in addresses
        return addresses[name]
    end for
    return ""
end function

' ---------------------------------------------------------------------------------- pairings

function loadSenders() as Object
    raw = m.registry.Read("senders")
    if raw = "" then return {}
    data = ParseJson(raw)
    if type(data) <> "roAssociativeArray" then return {}
    return data
end function

sub saveSender(sender as String, name as String, keyHex as String)
    senders = loadSenders()
    m.registry.Write("use_counter", Str(useCounter() + 1).Trim())
    senders[sender] = {key: keyHex, name: name, used: useCounter()}
    while senders.Count() > maxSenders()
        oldest = invalid
        for each id in senders
            if oldest = invalid or senders[id].used < senders[oldest].used then oldest = id
        end for
        senders.Delete(oldest)
    end while
    m.registry.Write("senders", FormatJson(senders))
    m.registry.Flush()
end sub

' Deletes one sender's pairing (it revoked it) or, with sender "", every pairing.
sub forgetSenders(sender as String)
    if sender = ""
        m.registry.Delete("senders")
    else
        senders = loadSenders()
        if not senders.DoesExist(sender) then return
        senders.Delete(sender)
        m.registry.Write("senders", FormatJson(senders))
    end if
    m.registry.Flush()
end sub

function pairedCount() as Integer
    return loadSenders().Count()
end function

function useCounter() as Integer
    value = m.registry.Read("use_counter")
    if value = "" then return 0
    return Val(value)
end function

' ---------------------------------------------------------------------------------- crypto

function bytesOf(text as String) as Object
    bytes = CreateObject("roByteArray")
    bytes.FromAsciiString(text)
    return bytes
end function

function hmacHex(secret as Object, parts as Object) as String
    hmac = CreateObject("roHMAC")
    if hmac.Setup("sha256", secret) <> 0 then return ""
    for each part in parts
        if type(part) = "String" or type(part) = "roString"
            if Len(part) > 0 then hmac.Update(bytesOf(part))
        else if part.Count() > 0
            hmac.Update(part)
        end if
    end for
    return LCase(hmac.Final().ToHexString())
end function

function keyBytes(keyHex as String) as Object
    bytes = CreateObject("roByteArray")
    bytes.FromHexString(keyHex)
    return bytes
end function

function context(conn as Object) as String
    return m.receiverId + "|" + conn.sender + "|" + conn.nonce + "|" + conn.senderNonce
end function

' What HELLO offers. receiverOffer() binds exactly these values.
function helloTerms() as Object
    return {proto: 2, maxWidth: 1920, maxHeight: 1080, maxBody: maxBody(), formats: ["png", "jpeg"], caps: ["nav1"]}
end function

' The receiver's terms as both sides bind them (PROTOCOL.md, IGTV/2): sorted lists, decimals.
function receiverOffer() as String
    t = helloTerms()
    return "proto=" + Str(t.proto).Trim() + ";max_width=" + Str(t.maxWidth).Trim() + ";max_height=" + Str(t.maxHeight).Trim() + ";max_body=" + Str(t.maxBody).Trim() + ";formats=" + joinSorted(t.formats) + ";caps=" + joinSorted(t.caps)
end function

' The sender's caps as both sides bind them.
function senderOffer(caps as Object) as String
    return "caps=" + joinSorted(caps)
end function

function joinSorted(items as Object) as String
    sorted = []
    for each item in items
        sorted.Push(item)
    end for
    sorted.Sort()
    text = ""
    for each item in sorted
        if text <> "" then text = text + ","
        text = text + item
    end for
    return text
end function

' The handshake context with both offers bound in; every IGTV2 MAC covers it.
function boundContext(ctx as String, offerR as String, offerS as String) as String
    return ctx + "|" + offerR + "|" + offerS
end function

' The exact text each handshake MAC covers (pure: checked by receiver_task_test.brs against the
' PROTOCOL.md vectors' inputs). The pairing key keeps the IGTV/1 derivation over the plain context.
function macInput(label as String, conn as Object) as String
    if label = "key" then return "IGTV1|key|" + context(conn)
    text = "IGTV2|" + label + "|" + boundContext(context(conn), receiverOffer(), senderOffer(conn.caps))
    if label = "welcome" then text = text + "|" + conn.session
    return text
end function

function pairingCode() as String
    value = Val(Left(randomHex(), 5), 16) mod 1000000
    code = Str(value).Trim()
    while Len(code) < 6
        code = "0" + code
    end while
    return code
end function

' ---------------------------------------------------------------------------------- connections

sub acceptConnection()
    sock = m.listener.Accept()
    if sock = invalid then return
    if m.conns.Count() >= maxConnections()
        sock.Close()
        return
    end if
    sock.SetMessagePort(m.port)
    sock.NotifyReadable(true)
    conn = {
        sock: sock, id: Str(sock.GetID()).Trim(), phase: "hello", nonce: randomHex(),
        sender: "", senderName: "", senderNonce: "", key: "", session: "", code: "", nav1: false, caps: [],
        seqIn: 0, seqOut: 0, deadline: now() + 30000, lastIn: now(), lastOut: now(),
        stage: "prefix", need: 16, got: 0, buffer: invalid, prefix: invalid, header: invalid,
        body: invalid, kind: 0, flags: 0, bodyLength: 0, open: true
    }
    conn.buffer = sized(16)
    m.conns[conn.id] = conn
    t = helloTerms()
    sendFrame(conn, 1, {
        proto: t.proto, receiver: m.receiverId, name: m.name, nonce: conn.nonce,
        max_width: t.maxWidth, max_height: t.maxHeight, max_body: t.maxBody, formats: t.formats,
        caps: t.caps
    })
end sub

function sized(size as Integer) as Object
    bytes = CreateObject("roByteArray")
    if size > 0 then bytes[size - 1] = 0
    return bytes
end function

sub serviceConnection(conn as Object)
    while conn.open
        want = conn.need - conn.got
        if want > 0
            if not conn.sock.IsReadable() then return
            received = conn.sock.Receive(conn.buffer, conn.got, want)
            if received <= 0
                endConnection(conn, "", "")
                return
            end if
            conn.got = conn.got + received
            if conn.got < conn.need then return
        end if
        advance(conn)
        if not conn.open then return
        if conn.sock.GetCountRcvBuf() <= 0 then return
    end while
end sub

' Moves the frame reader to its next stage once the current one is complete.
sub advance(conn as Object)
    if conn.stage = "prefix"
        p = conn.buffer
        if p[0] <> 73 or p[1] <> 71 or p[2] <> 84 or p[3] <> 86 or p[4] <> 1
            endConnection(conn, "protocol", "Not an Ignite TV sender.")
            return
        end if
        conn.kind = p[5]
        conn.flags = p[6] * 256 + p[7]
        headerLength = readU32(p, 8)
        conn.bodyLength = readU32(p, 12)
        expectMac = conn.phase = "active"
        if conn.kind < 1 or conn.kind > 12 or headerLength < 1 or headerLength > maxHeader() or conn.bodyLength < 0 or conn.bodyLength > maxBody() or (conn.bodyLength > 0 and conn.kind <> 6) or (expectMac and conn.flags <> 1) or (not expectMac and conn.flags <> 0)
            endConnection(conn, "protocol", "Invalid frame.")
            return
        end if
        conn.prefix = p
        nextStage(conn, "header", headerLength)
    else if conn.stage = "header"
        conn.header = conn.buffer
        if conn.bodyLength > 0
            nextStage(conn, "body", conn.bodyLength)
        else
            conn.body = CreateObject("roByteArray")
            afterBody(conn)
        end if
    else if conn.stage = "body"
        conn.body = conn.buffer
        afterBody(conn)
    else if conn.stage = "mac"
        expected = hmacHex(keyBytes(conn.key), [conn.session, conn.prefix, conn.header, conn.body])
        if LCase(conn.buffer.ToHexString()) <> expected or expected = ""
            endConnection(conn, "protocol", "Frame authentication failed.")
            return
        end if
        dispatch(conn)
    end if
end sub

sub afterBody(conn as Object)
    if conn.flags = 1
        nextStage(conn, "mac", 32)
    else
        dispatch(conn)
    end if
end sub

sub nextStage(conn as Object, stage as String, size as Integer)
    conn.stage = stage
    conn.need = size
    conn.got = 0
    conn.buffer = sized(size)
end sub

function readU32(bytes as Object, offset as Integer) as Integer
    high = bytes[offset]
    if high > 127 then return -1
    return ((high * 256 + bytes[offset + 1]) * 256 + bytes[offset + 2]) * 256 + bytes[offset + 3]
end function

' A complete, verified frame: parse the header and act on it, then wait for the next frame.
sub dispatch(conn as Object)
    header = ParseJson(conn.header.ToAsciiString())
    kind = conn.kind
    body = conn.body
    conn.prefix = invalid
    conn.header = invalid
    conn.body = invalid
    nextStage(conn, "prefix", 16)
    if type(header) <> "roAssociativeArray"
        endConnection(conn, "protocol", "Invalid frame header.")
        return
    end if
    conn.lastIn = now()
    if conn.phase = "active"
        seq = header.seq
        if not isInteger(seq) or seq <> conn.seqIn + 1
            endConnection(conn, "protocol", "Frame out of sequence.")
            return
        end if
        conn.seqIn = seq
        handleSession(conn, kind, header, body)
    else
        handleHandshake(conn, kind, header)
    end if
end sub

function isInteger(value as Dynamic) as Boolean
    t = type(value)
    return t = "Integer" or t = "roInteger" or t = "roInt" or t = "LongInteger"
end function

' True when `value` is a string equal to `expected` (never a type-mismatch error on bad input).
function isText(value as Dynamic, expected as String) as Boolean
    if type(value) <> "String" and type(value) <> "roString" then return false
    return value = expected
end function

function textField(header as Object, name as String, limit as Integer) as Dynamic
    value = header.Lookup(name)
    if type(value) <> "String" and type(value) <> "roString" then return invalid
    if Len(value) > limit then return invalid
    return value
end function

' ---------------------------------------------------------------------------------- handshake

sub handleHandshake(conn as Object, kind as Integer, header as Object)
    if conn.phase = "hello" and (kind = 2 or kind = 3)
        sender = header.Lookup("sender")
        nonce = header.Lookup("nonce")
        name = textField(header, "name", 64)
        if not isHexField(sender, 32) or not isHexField(nonce, 32) or name = invalid
            endConnection(conn, "protocol", "Invalid handshake.")
            return
        end if
        caps = senderCaps(header.Lookup("caps"))
        if caps = invalid
            endConnection(conn, "protocol", "Invalid handshake.")
            return
        end if
        conn.sender = sender
        conn.senderName = asciiText(name, 64)
        conn.senderNonce = nonce
        conn.caps = caps
        conn.nav1 = namesNav1(caps)
        if kind = 2
            known = loadSenders().Lookup(sender)
            proof = header.Lookup("mac")
            valid = known <> invalid and isHexField(proof, 64)
            if valid then valid = type(known) = "roAssociativeArray" and isHexField(known.Lookup("key"), 64)
            if valid then valid = hmacHex(keyBytes(known.key), [macInput("auth", conn)]) = proof
            if not valid
                ' Unknown sender or stale key: the sender may pair on this connection.
                sendFrame(conn, 12, {code: "unpaired", message: "Pair this sender first."})
                conn.sender = ""
                return
            end if
            conn.key = known.key
            welcome(conn, false)
        else
            for each id in m.conns
                if m.conns[id].phase = "pairing"
                    endConnection(conn, "busy", "Another pairing is in progress.")
                    return
                end if
            end for
            conn.phase = "pairing"
            conn.code = pairingCode()
            conn.deadline = now() + 120000
            publishPairing(conn)
        end if
    else if conn.phase = "pairing" and kind = 4
        code = conn.code
        conn.code = ""
        proof = header.Lookup("mac")
        if not isHexField(proof, 64) or hmacHex(bytesOf(code), [macInput("pair", conn)]) <> proof
            endConnection(conn, "bad_proof", "The pairing code did not match.")
            return
        end if
        conn.key = hmacHex(bytesOf(code), [macInput("key", conn)])
        saveSender(conn.sender, conn.senderName, conn.key)
        welcome(conn, true)
    else if kind = 9 or kind = 10
        endConnection(conn, "", "")
    else
        endConnection(conn, "protocol", "Unexpected frame.")
    end if
end sub

sub welcome(conn as Object, paired as Boolean)
    conn.session = randomHex()
    sendFrame(conn, 5, {
        session: conn.session, paired: paired,
        mac: hmacHex(keyBytes(conn.key), [macInput("welcome", conn)])
    })
    conn.phase = "active"
    conn.deadline = 0
    if m.active <> invalid and m.active.id <> conn.id then endConnection(m.active, "replaced", "")
    m.active = conn
    publishStatus("active", "Connected to " + conn.senderName)
end sub

' ---------------------------------------------------------------------------------- session

sub handleSession(conn as Object, kind as Integer, header as Object, body as Object)
    if kind = 6
        showPage(conn, header, body)
    else if kind = 7
        clearPage()
        publishStatus("active", "Connected to " + conn.senderName)
    else if kind = 9
        ' Liveness only.
    else if kind = 10
        ' A MAC-verified BYE: only this paired sender can revoke its own pairing.
        if revokes(header.Lookup("reason"))
            forgetSenders(conn.sender)
        end if
        endConnection(conn, "", "")
    else
        endConnection(conn, "protocol", "Unexpected frame.")
    end if
end sub

sub showPage(conn as Object, header as Object, body as Object)
    format = header.Lookup("format")
    title = textField(header, "title", 120)
    page = header.Lookup("page")
    total = header.Lookup("total")
    width = header.Lookup("width")
    height = header.Lookup("height")
    direction = header.Lookup("direction")
    kind = header.Lookup("kind")
    valid = title <> invalid and isInteger(page) and isInteger(total) and isInteger(width) and isInteger(height)
    if valid then valid = page >= 0 and total >= 1 and page < total and width >= 1 and width <= 1920 and height >= 1 and height <= 1080
    if valid then valid = (isText(format, "png") or isText(format, "jpeg")) and (isText(direction, "ltr") or isText(direction, "rtl"))
    if valid then valid = isText(kind, "book") or isText(kind, "notebook") or isText(kind, "demo")
    if valid then valid = body.Count() > 0
    if not valid
        endConnection(conn, "protocol", "Invalid page.")
        return
    end if
    extension = ".png"
    if format = "jpeg" then extension = ".jpg"
    path = "tmp:/igtv-" + conn.session.Left(8) + "-" + Str(header.seq).Trim() + extension
    if not body.WriteFile(path)
        endConnection(conn, "protocol", "The page could not be stored.")
        return
    end if
    m.stored.Push(path)
    ' Keep the page on screen and the one replacing it; older images are removed.
    while m.stored.Count() > 2
        m.files.Delete(m.stored.Shift())
    end while
    m.top.page = {
        seq: header.seq, uri: path, title: asciiText(title, 120), page: page, total: total,
        direction: direction, kind: kind, sender: conn.senderName
    }
end sub

sub reportShown(seq as Integer)
    conn = m.active
    if conn = invalid or seq <= 0 then return
    sendFrame(conn, 11, {page_seq: seq})
end sub

sub forwardKey(data as String)
    conn = m.active
    if conn = invalid then return
    parts = data.Split(":")
    if parts.Count() <> 3 then return
    key = parts[0]
    if not forwardableKey(key, conn.nav1) then return
    ' At most 10 keys per second reach the sender.
    if now() - m.keyWindowStart >= 1000
        m.keyWindowStart = now()
        m.keyWindowCount = 0
    end if
    if m.keyWindowCount >= 10 then return
    m.keyWindowCount = m.keyWindowCount + 1
    sendFrame(conn, 8, {key: key, shown: Val(parts[2])})
end sub

' Page keys reach every sender; nav1 keys reach only a sender that named nav1 (others never see
' them). Pure, so tools/brightscript/receiver_task_test.brs can check it off the device.
function forwardableKey(key as String, nav1 as Boolean) as Boolean
    if key = "left" or key = "right" or key = "rewind" or key = "fastforward" then return true
    return nav1 and (key = "up" or key = "down" or key = "ok" or key = "back")
end function

' A sender's optional caps (PROTOCOL.md): missing is none; otherwise an array of at most 8
' tokens ([a-z0-9][a-z0-9._-]{0,15}), or invalid, which ends the handshake. Unknown names are
' kept (they are bound into the MACs) and ignored. Pure, like forwardableKey.
function senderCaps(caps as Dynamic) as Dynamic
    if caps = invalid then return []
    if type(caps) <> "roArray" then return invalid
    if caps.Count() > 8 then return invalid
    names = []
    for each cap in caps
        if type(cap) <> "String" and type(cap) <> "roString" then return invalid
        if not isToken(cap) then return invalid
        names.Push(cap)
    end for
    return names
end function

function isToken(text as String) as Boolean
    if Len(text) < 1 or Len(text) > 16 then return false
    for i = 1 to Len(text)
        c = Asc(Mid(text, i, 1))
        lower = c >= 97 and c <= 122
        digit = c >= 48 and c <= 57
        if i = 1 and not (lower or digit) then return false
        if not (lower or digit or c = 46 or c = 95 or c = 45) then return false
    end for
    return true
end function

' True when a sender's caps (validated by senderCaps) name nav1; invalid for a malformed list.
function namesNav1(caps as Dynamic) as Dynamic
    names = senderCaps(caps)
    if names = invalid then return invalid
    for each cap in names
        if cap = "nav1" then return true
    end for
    return false
end function

' True when a BYE's reason revokes the sender's pairing (PROTOCOL.md, Pairing revocation).
function revokes(reason as Dynamic) as Boolean
    return isText(reason, "forgotten")
end function

' ---------------------------------------------------------------------------------- output

sub sendFrame(conn as Object, kind as Integer, header as Object)
    if not conn.open then return
    if conn.phase = "active"
        conn.seqOut = conn.seqOut + 1
        header.seq = conn.seqOut
    end if
    headerBytes = bytesOf(FormatJson(header))
    prefix = CreateObject("roByteArray")
    for each b in [73, 71, 84, 86, 1, kind, 0, 0]
        prefix.Push(b)
    end for
    if conn.phase = "active" then prefix[7] = 1
    appendU32(prefix, headerBytes.Count())
    appendU32(prefix, 0)
    frame = CreateObject("roByteArray")
    frame.Append(prefix)
    frame.Append(headerBytes)
    if conn.phase = "active"
        tag = CreateObject("roByteArray")
        tag.FromHexString(hmacHex(keyBytes(conn.key), [conn.session, prefix, headerBytes]))
        frame.Append(tag)
    end if
    offset = 0
    attempts = 0
    while offset < frame.Count()
        sent = conn.sock.Send(frame, offset, frame.Count() - offset)
        if sent > 0
            offset = offset + sent
        else
            attempts = attempts + 1
            if attempts > 50
                closeConnection(conn)
                return
            end if
            sleep(10)
        end if
    end while
    conn.lastOut = now()
end sub

sub appendU32(bytes as Object, value as Integer)
    bytes.Push((value >> 24) and 255)
    bytes.Push((value >> 16) and 255)
    bytes.Push((value >> 8) and 255)
    bytes.Push(value and 255)
end sub

' ---------------------------------------------------------------------------------- ending

sub endConnection(conn as Object, code as String, message as String)
    if code <> "" and conn.open
        if conn.phase = "active"
            sendFrame(conn, 10, {reason: code})
        else
            sendFrame(conn, 12, {code: code, message: message})
        end if
    end if
    closeConnection(conn)
end sub

sub closeConnection(conn as Object)
    if not conn.open then return
    conn.open = false
    conn.sock.Close()
    m.conns.Delete(conn.id)
    wasActive = m.active <> invalid and m.active.id = conn.id
    if wasActive
        m.active = invalid
        clearPage()
    end if
    if m.active <> invalid
        publishStatus("active", "Connected to " + m.active.senderName)
    else if conn.phase = "pairing" or wasActive
        publishIdle()
    end if
end sub

sub checkTimers()
    t = now()
    for each id in m.conns.Keys()
        conn = m.conns[id]
        if conn.phase = "active"
            if t - conn.lastIn > 30000
                endConnection(conn, "timeout", "")
            else if t - conn.lastOut >= 10000
                sendFrame(conn, 9, {})
            end if
        else if t > conn.deadline
            endConnection(conn, "timeout", "The handshake timed out.")
        end if
    end for
end sub

' ---------------------------------------------------------------------------------- scene state

sub clearPage()
    m.top.page = {seq: 0, uri: ""}
    removeStoredPages()
end sub

sub removeStoredPages()
    m.stored = []
    for each name in m.files.GetDirectoryListing("tmp:/")
        if Left(name, 5) = "igtv-" then m.files.Delete("tmp:/" + name)
    end for
end sub

sub publishIdle()
    publishStatus("idle", "")
end sub

sub publishStatus(state as String, message as String)
    nav1 = false
    if m.active <> invalid then nav1 = m.active.nav1
    m.top.status = {
        state: state, message: message, name: m.name, address: lanAddress(),
        id: Left(m.receiverId, 6), code: "", sender: "", nav1: nav1, paired: pairedCount()
    }
end sub

sub publishPairing(conn as Object)
    m.top.status = {
        state: "pairing", message: "", name: m.name, address: lanAddress(),
        id: Left(m.receiverId, 6), code: conn.code, sender: conn.senderName, nav1: false,
        paired: pairedCount()
    }
end sub

# What a satellite says to people, in English. Short sentences, no em-dash.

pairing-code-shown = To pair this device, type this code in Nestor:
# Said aloud, digits one by one. The bundled voice plays a recorded clip for each piece of text between
# the digits (voice/, recorded by nestor-satellite-python's scripts/voice.py): record them again after a change.
pairing-code-spoken = Pairing code: { $digits }. I repeat: { $digits }.
# Said aloud by a device woken while Nestor cannot be reached, from one recorded clip: record it again after a change.
core-unreachable-spoken = I can't reach Nestor right now.
pairing-headless = This device has no screen and no voice: to pair it, create an enrollment code in Nestor and set NESTOR_PAIRING_URI.
pairing-paired = Paired with Nestor.
pairing-expired = The pairing code expired. Here is a new one.
pairing-refused = { $reason ->
        [expired] This enrollment code has expired.
        [used] This enrollment code was already used.
        [cancelled] This enrollment code was cancelled.
       *[unknown] This enrollment code is not valid.
    } Use the device code instead.
pairing-already-refused = This enrollment code was already refused.
pairing-rate-limited = Too many wrong codes. Trying again in { $seconds } s.
pairing-busy = Too many devices are waiting to pair. Trying again in { $seconds } s.
identify-requested = Nestor asks this device to show itself.

error-protocol-unsupported = Nestor does not speak this device's protocol: update the device or Nestor.
error-pairing-refused = Nestor refused the pairing request: update the device.
error-not-pairing = This device is not waiting for a code.
error-method-not-declared = This device does not take enrollment codes that way.
error-enrollment-code = An enrollment code is 8 letters and digits, like K7QF-2M9X.
error-other-core = This pairing URI is for another Nestor.
error-token-refused = Nestor no longer knows this device: pair it again.
error-replaced = Another connection of this device took over: this one stops.
error-unreachable = Nestor cannot be reached.

link-insecure = Nestor does not let this device film over a plain connection: reach Nestor over https.
ice-skipped = This device does not use { $url }: it reaches STUN and TURN servers over UDP only, through a URL it can read, with the credentials a TURN server needs.
media-refused = Nestor asked for a camera or a call this device was not allowed or cannot give: refused.
media-failed = A session with Nestor failed ({ $error }).
media-timed-out = The session reached its { $seconds } s limit: ended.

microphone-failed = The microphone failed ({ $error }): trying again in { $seconds } s.
waking = { $state ->
        [awake] Listening.
       *[asleep] Asleep.
    }
core-unreachable = Woken, but Nestor cannot be reached: back to sleep.
wake-not-allowed = Woken, but Nestor does not take this device's microphone: back to sleep.
wake-in-call = Not woken: a call has the microphone.
wake-word-refused = A wake word heard that Nestor cannot be told ({ $error }): ignored.
wake-detection-failed = The wake word or voice activity detection broke: this device is now woken by hand only.
wake-word-applied = Wake word "{ $word }", heard by { $engine ->
        [model] its trained model
        [keywords] keyword spotting
       *[none] nothing: woken by hand only
    }.
wake-word-degraded = Wake word "{ $word }", heard by { $engine ->
        [model] its trained model
        [keywords] keyword spotting
       *[none] nothing: woken by hand only
    } ({ $error }).

tool-failed = The tool { $name } failed: { $error }

Signal
======

A ``signal`` notifier sends Signal messages to people or groups. Signal
has no public interface for programs, so a helper does the Signal part:
`signal-cli-rest-api <https://github.com/bbernhard/signal-cli-rest-api>`_,
which runs in Docker on the same Pi or another machine (there are
images for 32- and 64-bit ARM, so a Pi 2, 3, 4, 5 or Zero 2 W; not a
Pi 1 or Zero). kinomi hands it each message. Available since kinomi
1.6.

.. literalinclude:: /examples/catalog/notifications/signal.toml
   :language: toml
   :caption: notifications/signal.toml

Setting it up
-------------

1. A phone number for the sender. The simplest is to *link* the REST
   server to your own Signal account as an additional device (like
   Signal Desktop); messages then come from you. A number of its own
   (a prepaid SIM) gives kinomi its own contact.
2. Start the REST server, listening only on the Pi itself:

   .. code-block:: sh

      docker run -d --name signal-api --restart=always \
        -p 127.0.0.1:8080:8080 \
        -v $HOME/.local/share/signal-api:/home/.local/share/signal-cli \
        -e MODE=native bbernhard/signal-cli-rest-api

   On 32-bit ARM, ``native`` falls back to ``normal``, which starts
   signal-cli (Java) for every message: many seconds on a Pi, possibly
   more than kinomi's 15 s per attempt. ``MODE=json-rpc`` keeps it
   running and answers at once, but needs more memory; see the server's
   documentation.
3. Link it: open ``http://127.0.0.1:8080/v1/qrcodelink?device_name=kinomi``
   on the Pi (or through an SSH tunnel) and scan the QR code in Signal
   on your phone (*Settings*, *Linked devices*). Or register a number of
   its own as the server's documentation describes.
4. ``number`` is the sender's number; ``recipients`` are phone numbers
   in international format, or groups: ``curl
   http://127.0.0.1:8080/v1/groups/+491701234567`` lists them with their
   ``id`` (``group.…``).

The REST server has no password: whoever can reach it can send messages
in your name. Keep it on ``127.0.0.1`` (as above) or in a network only
you use.

Messages to yourself (your own number as recipient) arrive in "Note to
Self", without a notification on the phone. Send to another number or a
group to be woken up.

Keys
----

.. list-table::
   :header-rows: 1
   :widths: 25 20 55

   * - Key
     - Default
     - Meaning
   * - ``url``
     - (required)
     - The REST server, e.g. ``http://127.0.0.1:8080``.
   * - ``number``
     - (required)
     - The sender: ``+`` and the number with country code.
   * - ``recipients``
     - (required)
     - 1 to 20: numbers (``+49...``), groups (``group.…``) or account
       UUIDs.

Messages you may see
--------------------

.. list-table::
   :widths: 30 70

   * - ``HTTP 400``
     - The REST server refused the message: a recipient is unknown, or
       the sender is not registered or linked there. Its log says more
       (``docker logs signal-api``).
   * - ``connection refused``, ``timeout``
     - The REST server is not running, or listens on another port.

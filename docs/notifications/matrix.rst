Matrix
======

A ``matrix`` notifier posts messages into a Matrix room (Element and
other clients), on matrix.org or your own homeserver. Available since
kinomi 1.6.

.. literalinclude:: /examples/catalog/notifications/matrix.toml
   :language: toml
   :caption: notifications/matrix.toml

Setting it up
-------------

1. Create an account for kinomi on your homeserver (e.g.
   ``@kinomi:example.org``). A separate account is best: kinomi's messages
   then come from "kinomi", and its token gives access to nothing else.
2. Log in as that account in Element, create a room or invite it into an
   existing one, and accept the invitation.
3. The room ID: room settings, *Advanced*, "Internal room ID"
   (``!...``). The address (``#room:example.org``) does not work.
4. The homeserver's address for programs: in Element, *All settings*,
   *Help & About*, *Advanced*, "Homeserver" (for matrix.org:
   ``https://matrix-client.matrix.org``). It can differ from the domain in
   the account name, and kinomi does not look it up by itself.
5. An access token of its own for kinomi, with a login by password (the
   token that Element shows in its settings belongs to Element's session
   and may expire after minutes, e.g. on matrix.org). Enter kinomi's
   account name and password when asked:

   .. code-block:: sh

      read -p 'user: ' u; read -s -p 'password: ' p; echo
      printf '{"type":"m.login.password","identifier":{"type":"m.id.user","user":"%s"},"password":"%s","initial_device_display_name":"uptime-kinomi"}' "$u" "$p" |
        curl -s -X POST -H 'Content-Type: application/json' --data-binary @- \
          https://matrix-client.matrix.org/_matrix/client/v3/login

   (Type a ``\`` before any ``"`` or ``\`` in the password.) The answer
   contains ``"access_token":"..."``. Store the token in a file:

   .. code-block:: sh

      echo 'syt_...' > ~/.config/uptime-kinomi/secrets/matrix.token
      chmod 600 ~/.config/uptime-kinomi/secrets/matrix.token

   It stays valid until that session ("uptime-kinomi" in the account's
   list of sessions) is logged out.

The messages are normal text messages, so everyone in the room gets a
notification as for any message.

In an encrypted room, kinomi's messages arrive unencrypted (Element marks
them). Use a room without encryption for them, or accept the mark: the
messages only contain kinomi's short summary.

Keys
----

.. list-table::
   :header-rows: 1
   :widths: 30 15 55

   * - Key
     - Default
     - Meaning
   * - ``homeserver``
     - (required)
     - The homeserver's address for programs (step 4), e.g.
       ``https://matrix-client.matrix.org``.
   * - ``room_id``
     - (required)
     - ``!...``, see above.
   * - ``access_token`` / ``access_token_file``
     - (one required)
     - The token, better in a file.

Messages you may see
--------------------

.. list-table::
   :widths: 30 70

   * - ``HTTP 401``
     - The token is wrong or was revoked (logged out).
   * - ``HTTP 403``
     - kinomi's account is not in the room (invite it and accept).
   * - ``HTTP 404``
     - Wrong ``homeserver`` URL.
   * - ``HTTP 429``
     - Too many messages; the homeserver slows kinomi down.

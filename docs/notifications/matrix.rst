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
4. The access token: as kinomi's account in Element, *All settings*,
   *Help & About*, *Access Token*. Store it in a file, then **do not log
   out** of that session (logging out revokes the token; close the
   browser tab instead):

   .. code-block:: sh

      echo 'syt_...' > ~/.config/uptime-kinomi/secrets/matrix.token
      chmod 600 ~/.config/uptime-kinomi/secrets/matrix.token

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
     - The homeserver's URL, e.g. ``https://matrix.org``.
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

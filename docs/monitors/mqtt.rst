MQTT monitors
=============

An ``mqtt`` monitor logs in to an MQTT broker, the message hub of most
home automation (e.g. Mosquitto, also as the Home Assistant add-on, or
EMQX). It can also wait for a message on a topic: is the Zigbee bridge
online, does the weather station still report? Available since kinomi
1.6.

.. literalinclude:: /examples/catalog/monitors/mqtt-broker.toml
   :language: toml
   :caption: monitors/mqtt-broker.toml

Without ``topic``, the check succeeds when the broker accepts the
connection and the login. A plain ``tcp`` monitor on port 1883 only knows
that the port is open; this one knows that the broker works and that
kinomi's password still does.

Is a device online?
-------------------

Many devices keep their state in a *retained* message, which the broker
sends at once to everyone who subscribes:

.. literalinclude:: /examples/catalog/monitors/zigbee-bridge.toml
   :language: toml
   :caption: monitors/zigbee-bridge.toml

Other examples: ``tele/<device>/LWT`` with ``Online`` (Tasmota),
``shellies/<device>/online`` with ``true`` (Shelly, first generation).
Check with ``mosquitto_sub -v -t '<topic>'`` that a message arrives at
once; if not, it is not retained.

For a sensor that publishes regularly without retained messages, set
``timeout`` longer than its reporting interval (and ``interval`` longer
than that): the check waits until a message arrives.

``topic`` may contain the wildcards ``+`` and ``#``; then any message on a
matching topic counts. kinomi only searches the message for ``expect``; it
never shows or stores it.

Login and encryption
--------------------

Give the broker an account of its own for kinomi, allowed to read the
topics it checks. Keep the password in a file:

.. code-block:: sh

   echo 'the password' > ~/.config/uptime-kinomi/secrets/mqtt.password
   chmod 600 ~/.config/uptime-kinomi/secrets/mqtt.password

Without ``tls = true`` the password travels unencrypted, as with every
MQTT client on port 1883; ``check-config`` warns unless the broker runs on
the same machine. That is usually fine in your own LAN. With ``tls =
true`` (port 8883), the certificate is checked and its expiry watched,
as for :doc:`tcp`.

Keys
----

.. list-table::
   :header-rows: 1
   :widths: 25 20 55

   * - Key
     - Default
     - Meaning
   * - ``host``
     - (required)
     - The broker.
   * - ``port``
     - 1883, 8883 with TLS
     -
   * - ``tls``
     - ``false``
     - TLS from the first byte (MQTTS).
   * - ``tls_verify``, ``tls_expiry_warn``, ``tls_expiry_fail``
     - as for :doc:`tcp`
     - Only with ``tls = true``.
   * - ``username``
     - none
     - Needs ``password`` or ``password_file``.
   * - ``password`` / ``password_file``
     - none
     - The password, better in a file.
   * - ``topic``
     - none
     - Wait for a message on this topic (1-256 bytes).
   * - ``expect``
     - none
     - The message must contain this text (needs ``topic``).

Messages you may see
--------------------

.. list-table::
   :widths: 40 60

   * - ``connected``, ``message received``, ``message ok``
     - All good.
   * - ``MQTT: bad user name or password``, ``MQTT: not authorized``
     - The login is wrong, or the account may not connect.
   * - ``MQTT: server unavailable``, ``MQTT: client ID refused``,
       ``MQTT: protocol version refused``
     - The broker refuses connections for now, or does not speak MQTT
       3.1.1.
   * - ``MQTT: subscription refused``
     - The account may not read ``topic`` (check the broker's ACL).
   * - ``no message``
     - Nothing arrived on ``topic`` within ``timeout``: the device is off,
       or it does not publish retained messages (see above).
   * - ``unexpected message``
     - Messages arrived, but none contained ``expect`` (e.g. ``offline``).
   * - ``message too large (over 64 KiB)``
     - The topic carries big messages (e.g. images); check another one.
   * - ``invalid reply``
     - Something else than an MQTT broker answers on that port (e.g.
       MQTT over WebSockets, which kinomi does not speak).
   * - ``connection refused``, ``connection closed``, ``timeout``,
       ``host not found``, ``TLS ...``
     - The broker is not reachable, closed the connection, or its
       certificate is not valid.

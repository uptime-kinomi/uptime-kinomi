E-mail (SMTP)
=============

An ``smtp`` notifier sends e-mails through a mail server, usually the one
of your e-mail provider, with the same account a mail program would use.
kinomi speaks SMTP itself: nothing else needs to be installed on the Pi.
Available since kinomi 1.5.

.. literalinclude:: /examples/catalog/notifications/mail.toml
   :language: toml
   :caption: notifications/mail.toml

Store the password in its own file, readable only by you:

.. code-block:: sh

   echo 'the password' > ~/.config/uptime-kinomi/secrets/smtp.password
   chmod 600 ~/.config/uptime-kinomi/secrets/smtp.password

Many providers want an *app password* for programs instead of your normal
password (Gmail, iCloud, Outlook.com with two-factor login, and others):
create one in your account settings and use that. Better still is an
account of its own for kinomi.

The message
-----------

The subject is the title of the event, the text the one line of
:doc:`index`, for example:

.. code-block:: text

   Subject: Web shop is DOWN

   DOWN: Web shop (HTTP 503) at 2026-10-22 16:03 CEST

The mail comes from ``uptime-kinomi <from>`` and is marked as automatic,
so out-of-office replies do not answer it.

Encryption
----------

``tls`` decides how the connection is encrypted; the port follows from it:

.. list-table::
   :header-rows: 1
   :widths: 20 15 65

   * - ``tls``
     - Port
     - When
   * - ``"starttls"``
     - 587
     - The default, for the submission port of almost every provider.
       kinomi refuses to continue if the server does not offer
       encryption, so your password never travels in plain text.
   * - ``"implicit"``
     - 465
     - Providers that use port 465 ("SSL/TLS" in mail program settings).
   * - ``"none"``
     - 25
     - Only for a mail server on the same machine (``host =
       "localhost"`` or ``127.0.0.1``); another host warns. Never with
       ``username``: a password is not sent unencrypted
       (``check-config`` error). Addresses like ``root@localhost`` work.

The server's certificate is checked like for websites. Set ``port`` only
if your provider uses an unusual one.

Not supported: providers that only allow logins through OAuth, as
Microsoft 365 does for many organisations. For those, use another
notifier, or a separate mailbox at a provider that allows app passwords.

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
     - The mail server, e.g. ``smtp.example.org``.
   * - ``port``
     - by ``tls``
     - 587, 465 or 25, see above.
   * - ``tls``
     - ``"starttls"``
     - ``"starttls"``, ``"implicit"`` or ``"none"``.
   * - ``tls_verify``
     - ``true``
     - ``false`` accepts any certificate (warns).
   * - ``username``
     - none
     - The login, often the e-mail address. Needs ``password``.
   * - ``password`` / ``password_file``
     - none
     - The password, better in a file.
   * - ``from``
     - (required)
     - The sender address. Many servers only accept your own address.
   * - ``to``
     - (required)
     - 1 to 20 recipient addresses. If the server refuses some of them,
       the others still get the message.

Messages you may see
--------------------

When a message cannot be sent, the log has ``event=NOTIFY ... ok=false``
with one of these:

.. list-table::
   :widths: 45 55

   * - ``SMTP 535 after AUTH``
     - User name or password wrong (or an app password is needed).
   * - ``SMTP 530 after MAIL FROM``
     - The server wants a login: set ``username`` and ``password``.
   * - ``SMTP 550 after RCPT TO``, ``SMTP 553 after MAIL FROM``
     - The server does not accept a recipient, or ``from`` (use your own
       address).
   * - ``SMTP 550 after RCPT TO for 1 of 2 recipients (sent to the
       others)``
     - One address is refused (a typo?); the others got the message. It
       is not sent again.
   * - ``SMTP: server offers no STARTTLS``
     - Wrong port or ``tls`` setting; or something in between removes
       the encryption.
   * - ``SMTP: server offers no AUTH PLAIN or LOGIN``
     - The server wants another login method (e.g. only OAuth).
   * - ``SMTP: invalid reply``
     - The other side does not speak SMTP (wrong port?).
   * - ``SMTP: timeout after the message (maybe sent; not sent again)``
     - The server did not confirm the end of the message. It may have
       arrived, so kinomi does not send it again.
   * - ``timeout``, ``connection refused``, ``connection closed``,
       ``TLS ...``
     - The server cannot be reached, closed the connection, or its
       certificate is not valid.

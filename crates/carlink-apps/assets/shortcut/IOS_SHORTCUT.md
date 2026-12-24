# Send to Car: iOS Shortcuts

Two shortcuts and two automations, built once in the Shortcuts app on the
iPhone:

- **Send to Car** sends a place, a map link or typed text to the car from the
  Share Sheet, the Home Screen or Siri. On its first run it pairs the phone
  with the car and stores the token it receives.
- **Flush Car Queue** sends what was saved while the car was out of reach.
- Two personal automations run **Flush Car Queue** when the phone joins the
  car's Wi-Fi or connects to the car's Bluetooth.

Action names below are the ones the Shortcuts app shows in its action search.
Words in *italics* are variables you pick from the variable bar above the
keyboard ("Select Variable").

## What you need first

1. The car's address. Two forms are used, in this order:
   - `http://fordpilink.local:8787` (the name of the Pi; if you changed it, use
     your own name here and in every step below)
   - `http://<reserved-ip>:8787`: the fixed address the car's Wi-Fi router
     hands to the Pi. Reserve it once in the router's DHCP settings and write
     the number down, for example `http://192.168.1.50:8787`. Everywhere this
     guide says `<reserved-ip>`, type that number.
2. iCloud Drive turned on, so the Shortcuts app has its own `Shortcuts`
   folder. Both shortcuts keep two small files there:
   - `Shortcuts/car-token.txt`: the phone's token for the car. Treat it like
     a password: do not paste it into a note or a message.
   - `Shortcuts/car-queue.txt`: destinations waiting for the car, one JSON
     line each.
3. For the first run only: the car in front of you. On the car screen open
   Settings, then "Send from iPhone", to show the six-digit code. The code is
   valid for about five minutes; five wrong codes lock pairing for five
   minutes.

The first time a shortcut contacts the car, iOS asks whether Shortcuts may
find devices on the local network, and whether the shortcut may connect to
`fordpilink.local`. Answer **Allow** / **Always Allow** to both.

## Shortcut 1: Send to Car

Create a new shortcut, name it **Send to Car**. Open its details (the "i"
button): turn on **Show in Share Sheet**; under Share Sheet Types keep
**URLs**, **Text**, **Maps Links**, **Locations** and **Contacts**, turn the
others off.

Add these actions in order.

### A. Read the input

1. **If** *Shortcut Input* **does not have any value**
   - **Ask for Input**: type **Text**, prompt `Where to?`
   - **Set Variable** `Raw` to *Provided Input*
2. **Otherwise**
   - **Get Text from Input** (input: *Shortcut Input*)
   - **Set Variable** `Raw` to *Text*
3. **End If**
4. **If** *Raw* **does not have any value**: **Stop This Shortcut**. **End If**
5. **Current Date**, then **Format Date**: Date Format **ISO 8601**, **Include
   ISO 8601 Time** on. **Set Variable** `SentAt` to *Formatted Date*.

Optional (UNCONFIRMED, U10): when the shared item is a Location, **Get Details
of Locations** can supply Latitude and Longitude as `Lat` and `Lon`. The car
reads the place out of `Raw` in any case, so this guide leaves `lat` and `lon`
empty.

### B. Pair Car (runs only while there is no token)

6. **Get File from Folder**: folder **Shortcuts**, path `car-token.txt`,
   **Error If Not Found** off. **Set Variable** `Token` to *File*.
7. **If** *Token* **does not have any value**
   1. **Ask for Input**: type **Number**, prompt `Code on the car screen`.
      **Set Variable** `Code` to *Provided Input*.
   2. **Get Device Details**: detail **Device Name**.
   3. **Get Contents of URL**
      - URL: `http://fordpilink.local:8787/api/v1/pair`
      - Method: **POST**
      - Request Body: **JSON** with two **Text** fields:
        `code` = *Code*, `device` = *Device Name*
   4. **Get Dictionary Value**: **Value** for key `token` in *Contents of
      URL*. **Set Variable** `Token` to *Dictionary Value*.
   5. **If** *Token* **does not have any value**
      - **Get Dictionary Value**: **Value** for key `error` in *Contents of
        URL*
      - **Show Alert**: `Pairing failed: ` *Dictionary Value* (the car says
        why: a wrong code with the tries left, pairing not open, or pairing
        locked)
      - **Stop This Shortcut**
   6. **End If**
   7. **Save File**: input *Token*, destination folder **Shortcuts**, **Ask
      Where to Save** off, subpath `car-token.txt`, **Overwrite If File
      Exists** on.
8. **End If**

The `code` field must be six digits as text. If the code on the car starts
with a zero and the Number input drops it, change step 7.1 to type **Text**.

If `fordpilink.local` cannot be reached during pairing, the alert in step 7.5 shows
an empty reason: change the URL in step 7.3 to
`http://<reserved-ip>:8787/api/v1/pair` and run the shortcut again.

### C. Send, first to `fordpilink.local`

9. **Text**: `Bearer ` followed by the variable *Token* (one space after
   `Bearer`). **Set Variable** `Auth` to *Text*.
10. **Get Contents of URL**
    - URL: `http://fordpilink.local:8787/api/v1/destination`
    - Method: **POST**
    - Headers: `Authorization` = *Auth*
    - Request Body: **JSON** with these **Text** fields:
      `input` = *Raw*, `sent_at` = *SentAt*, `source` = `shortcut`
      (add `lat` and `lon` as **Number** fields only if you built the
      optional Location step; leave them out otherwise)
11. **Set Variable** `Reply` to *Contents of URL*.
12. **Get Dictionary Value**: **Value** for key `status` in *Reply*. **Set
    Variable** `Status` to *Dictionary Value*.

### D. Otherwise: the reserved IP, then the queue

13. **If** *Status* **does not have any value**
    1. **Get Dictionary Value**: **Value** for key `error` in *Reply*. **Set
       Variable** `Problem` to *Dictionary Value*.
    2. **If** *Problem* **contains** `token` (the car answered 401: this
       phone's token is unknown or was revoked)
       - **Get File from Folder**: folder **Shortcuts**, path
         `car-token.txt`, **Error If Not Found** off
       - **Delete Files**: *File*, **Delete Immediately** on
       - **Show Alert**: `The car no longer knows this phone. Open "Send from
         iPhone" on the car screen and run Send to Car again to pair.`
       - **Stop This Shortcut**
    3. **End If**
    4. **If** *Problem* **has any value** (the car answered, but refused the
       request, for example 400 or 429)
       - **Show Notification**: `Car refused: ` *Problem*
       - **Stop This Shortcut**
    5. **End If**
    6. **Get Contents of URL**: exactly as step 10, but with the URL
       `http://<reserved-ip>:8787/api/v1/destination`.
    7. **Set Variable** `Reply` to *Contents of URL*.
    8. **Get Dictionary Value**: **Value** for key `status` in *Reply*. **Set
       Variable** `Status` to *Dictionary Value*.
    9. **If** *Status* **does not have any value** (the car is not reachable
       at either address)
       - **Dictionary** with two **Text** items: `input` = *Raw*, `sent_at` =
         *SentAt*
       - **Append to Text File**: text *Dictionary*, folder **Shortcuts**,
         file path `car-queue.txt`, **Make New Line** on. (A dictionary
         placed in a text field is written as one line of JSON.)
       - **Show Notification**: `Saved - will send when you reach the car`
       - **Stop This Shortcut**
    10. **End If**
14. **End If**

When a **Get Contents of URL** fails outright (no route, time-out), Shortcuts
on some iOS versions stops the shortcut with its own error banner instead of
continuing to the next step. If you see that banner instead of "Saved - will
send when you reach the car", this is the U9 item: tell the developer, and
until then run **Send to Car** only when the phone is on the car's Wi-Fi.

### E. Tell the owner

15. **Get Dictionary Value**: **Value** for key `label` in *Reply*. **Set
    Variable** `Label` to *Dictionary Value*.
16. **Show Notification** with the text for *Status* from the table below.
    The simplest form is one notification: `Car: ` *Status* ` - ` *Label*.
    For the wording in the table, add one **If** *Status* **is** ... block
    per row.

## Reply statuses

| `status` | Meaning for the owner | Notification |
| --- | --- | --- |
| `started` | The app is navigating | "Navigating to <label>" |
| `pending_confirm` | A banner waits on the car while it drives | "Tap Go on the car screen" |
| `needs_tap` | The app shows a place or a results list that needs one tap | "Tap Go on the car screen" |
| `saved` | Saved to recent destinations only (sent more than 12 hours ago, or `action` was `save`) | "Saved <label>" |
| `needs_choice` | Several matches; choose on the car | "Choose the match on the car screen" |
| `queued` (HTTP 503) | The navigation app is still starting; the car keeps it and offers it on screen when ready | "Queued for the car" |
| `failed` (HTTP 200) | The car could not start it | Show `reason` from the reply |

Replies without `status` carry `error` instead:

| HTTP | `error` | What to do |
| --- | --- | --- |
| 401 | `missing token`, `unknown token` | Step D.2 deletes the token file; pair again |
| 400 | names the bad field, for example `sent_at is not an ISO 8601 time` | Fix the shortcut step that builds that field |
| 403 | `not on the car network` | The phone is not on the car's Wi-Fi |
| 429 | `too many requests` | Wait a minute |

Optional request fields, all **Text**: `app` (`default`, `waze` or `gmaps`),
`action` (`navigate`, `preview` or `save`), `label`.

## Shortcut 2: Flush Car Queue

Create a second shortcut named **Flush Car Queue** (not in the Share Sheet).

### A. Anything to send?

1. **Get File from Folder**: folder **Shortcuts**, path `car-queue.txt`,
   **Error If Not Found** off. **Set Variable** `QueueFile` to *File*.
2. **If** *QueueFile* **does not have any value**: **Stop This Shortcut**.
   **End If**
3. **Get File from Folder**: folder **Shortcuts**, path `car-token.txt`,
   **Error If Not Found** off. **Set Variable** `Token` to *File*.
4. **If** *Token* **does not have any value**
   - **Show Notification**: `Pair the phone first: run Send to Car at the car`
   - **Stop This Shortcut**
5. **End If**
6. **Text**: `Bearer ` followed by *Token*. **Set Variable** `Auth` to *Text*.

### B. Wait for the car (it boots with the truck): `/healthz` for up to 60 s

7. **Text**: `http://fordpilink.local:8787`. **Set Variable** `Base` to *Text*.
8. **Repeat** `12` times
   1. **If** *Up* **does not have any value**
      1. **Get Contents of URL**: URL *Base*`/healthz`, Method **GET**.
      2. **Get Dictionary Value**: **Value** for key `ok` in *Contents of
         URL*. **Set Variable** `Up` to *Dictionary Value*.
      3. **If** *Up* **does not have any value**
         - **Get Contents of URL**: URL `http://<reserved-ip>:8787/healthz`,
           Method **GET**.
         - **Get Dictionary Value**: **Value** for key `ok` in *Contents of
           URL*. **Set Variable** `Up` to *Dictionary Value*.
         - **If** *Up* **has any value**: **Text**
           `http://<reserved-ip>:8787`, **Set Variable** `Base` to *Text*.
           **End If**
      4. **End If**
      5. **If** *Up* **does not have any value**: **Wait** `5` seconds.
         **End If**
   2. **End If**
9. **End Repeat**
10. **If** *Up* **does not have any value**: **Stop This Shortcut** (the
    queue file stays as it is and is tried again at the next trigger).
    **End If**

Twelve rounds with a 5 second wait give the car 60 seconds to come up.

### C. Send every line with its original time

11. **Split Text**: *QueueFile* by **New Lines**.
12. **Set Variable** `Missed` to an empty **Text** action (so it exists).
13. **Repeat with Each** item in *Split Text*
    1. **If** *Repeat Item* **has any value**
       1. **Get Dictionary from Input**: *Repeat Item*. **Set Variable**
          `Entry` to *Dictionary*.
       2. **Get Contents of URL**
          - URL: *Base*`/api/v1/destination`
          - Method: **POST**
          - Headers: `Authorization` = *Auth*
          - Request Body: **JSON** with **Text** fields:
            `input` = *Entry* (key `input`), `sent_at` = *Entry* (key
            `sent_at`), `source` = `shortcut`
       3. **Get Dictionary Value**: **Value** for key `status` in *Contents
          of URL*.
       4. **If** *Dictionary Value* **has any value**
          - **Add to Variable** `Sent`: *Repeat Item*
       5. **Otherwise**
          - **Add to Variable** `Missed`: *Repeat Item*
       6. **End If**
    2. **End If**
14. **End Repeat**

`sent_at` is the time the destination was saved on the phone, not the time of
the flush: the car starts navigation only for destinations younger than 12
hours and files older ones under recents (`status` is then `saved`).

### D. Clear the file only when every line got a reply with `status`

15. **Count** **Items** in *Missed*. (The empty Text from step 12 counts as
    one item, so "nothing missed" is a count of 1.)
16. **If** *Count* **is** `1`
    - **Delete Files**: *QueueFile*, **Delete Immediately** on
    - **Count** **Items** in *Sent*
    - **Show Notification**: `Sent ` *Count* ` destinations to car`
17. **Otherwise**
    - **Show Notification**: `Some destinations could not be sent; they stay
      queued` (the file is left untouched, so nothing is lost; lines that
      did go through are sent again at the next flush)
18. **End If**

## Automations

Create both in the **Shortcuts app** (Automation tab, "+", **Create Personal
Automation**). Automations created from the Home app are known to fail on
"Get Contents of URL".

1. **Wi-Fi**: Network = the car's Wi-Fi name, **Run Immediately**, **Notify
   When Run** off. Action: **Run Shortcut** > **Flush Car Queue**.
2. **Bluetooth**: Device = the car's Pi (the name the iPhone shows for the
   hands-free pairing), **Is Connected**, **Run Immediately**, **Notify When
   Run** off. Action: **Run Shortcut** > **Flush Car Queue**. This covers the
   case where the phone joins the Wi-Fi late.

On older iOS versions "Run Immediately" is the switch **Ask Before Running**:
turn it **off** and confirm "Don't Ask".

**UNCONFIRMED, to check with the truck:**

- U9: whether Shortcuts on the current iOS may call plain `http://fordpilink.local`
  at all, and whether the Starlink router passes the `.local` name between
  Wi-Fi clients. The reserved-IP attempt in both shortcuts is the fallback.
- U12: whether the Wi-Fi and Bluetooth automations really run with no
  confirmation tap on the current iOS. If one of them asks, the queue is
  still sent the next time **Send to Car** or **Flush Car Queue** is run by
  hand.

## Without Shortcuts

Open `http://fordpilink.local:8787/` in Safari (or the reserved-IP address). The
page pairs itself with the code from the car screen and keeps its own token;
that token is separate from the one in `car-token.txt` and cannot be copied
into the shortcut.

## Privacy

Destinations are personal. The shortcuts send them only to the car's two
addresses above and keep unsent ones only in `Shortcuts/car-queue.txt` on the
owner's iCloud Drive. The car stores only a hash of the token and never
sends the token back after pairing. To remove a phone, revoke it on the car
(Settings, "Send from iPhone") and delete `Shortcuts/car-token.txt`.

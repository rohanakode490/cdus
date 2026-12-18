---
title: CDUS Relay Server
emoji: 📡
colorFrom: blue
colorTo: indigo
sdk: docker
pinned: false
---

# CDUS Relay Server

Secure signaling and relay server for the Cross-Device Unified System (CDUS).

## Features
- Real-time signaling via WebSockets
- TURN credentials for P2P fallbacks
- Built-in monitoring dashboard
- Secure device registration

## Configuration
- `TURN_SECRET`: shared secret of your TURN server. TURN is disabled without it.
- `TURN_URL`: address of the TURN server (default `turn:localhost:3478`).

Devices sign every request with their own key, so there are no accounts or passwords.

## Monitoring
Access the dashboard at the root URL of this Space.

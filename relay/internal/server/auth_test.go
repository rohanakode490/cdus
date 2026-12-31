package server

import (
	"bytes"
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"encoding/base64"
	"log/slog"
	"math/big"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
	"time"

	"cdus-relay/internal/hub"
	"cdus-relay/internal/store"

	"github.com/gorilla/websocket"
)

type device struct {
	id  string
	key ed25519.PrivateKey
}

// newDevice builds an ID the way libp2p does: base58 of the wrapped public key.
func newDevice() device {
	pub, key, _ := ed25519.GenerateKey(rand.Reader)
	n := new(big.Int).SetBytes(append([]byte{0x00, 0x24, 0x08, 0x01, 0x12, 0x20}, pub...))
	const alphabet = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"
	id := ""
	for mod := new(big.Int); n.Sign() > 0; {
		n.DivMod(n, big.NewInt(58), mod)
		id = string(alphabet[mod.Int64()]) + id
	}
	return device{id: "1" + id, key: key}
}

func (d device) headers(method, path, body string, at time.Time) http.Header {
	ts := strconv.FormatInt(at.Unix(), 10)
	sig := ed25519.Sign(d.key, []byte(method+"\n"+path+"\n"+ts+"\n"+body))
	h := http.Header{}
	h.Set("X-CDUS-Device", d.id)
	h.Set("X-CDUS-Time", ts)
	h.Set("X-CDUS-Signature", base64.StdEncoding.EncodeToString(sig))
	return h
}

func startRelay(t *testing.T) string {
	t.Setenv("TURN_SECRET", "test-secret")
	db, err := store.NewSQLiteStore(filepath.Join(t.TempDir(), "relay.db"))
	if err != nil {
		t.Fatal(err)
	}
	logger := slog.New(slog.NewTextHandler(os.Stderr, nil))
	h := hub.NewHub(db, logger)
	ctx, cancel := context.WithCancel(context.Background())
	go h.Run(ctx)
	ts := httptest.NewServer(NewServer(db, h, logger).Routes())
	t.Cleanup(func() { ts.Close(); cancel(); db.Close() })
	return ts.URL
}

// call sends a request signed by signer; a nil signer sends it unsigned.
func call(t *testing.T, relay string, signer *device, method, target, body string) int {
	t.Helper()
	req, _ := http.NewRequest(method, relay+target, bytes.NewBufferString(body))
	if signer != nil {
		req.Header = signer.headers(method, req.URL.Path, body, time.Now())
	}
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	return resp.StatusCode
}

func expect(t *testing.T, what string, got, want int) {
	t.Helper()
	if got != want {
		t.Errorf("%s: got %d, want %d", what, got, want)
	}
}

func register(t *testing.T, relay string, d device, revokers ...device) {
	t.Helper()
	ids := []string{}
	for _, r := range revokers {
		ids = append(ids, `"`+r.id+`"`)
	}
	body := `{"uuid":"` + d.id + `","public_key":"k","revokers":[` + strings.Join(ids, ",") + `]}`
	expect(t, "register", call(t, relay, &d, "POST", "/v1/register", body), 201)
}

func revoke(t *testing.T, relay string, by *device, target device) int {
	return call(t, relay, by, "POST", "/v1/revoke", `{"uuid":"`+target.id+`"}`)
}

func turn(t *testing.T, relay string, signer *device, id string) int {
	return call(t, relay, signer, "GET", "/v1/turn?uuid="+id, "")
}

func TestKnowingAnIDIsNotEnough(t *testing.T) {
	relay := startRelay(t)
	victim, attacker := newDevice(), newDevice()
	register(t, relay, victim)

	for _, signer := range []*device{nil, &attacker} {
		expect(t, "turn", turn(t, relay, signer, victim.id), 401)
		expect(t, "register", call(t, relay, signer, "POST", "/v1/register", `{"uuid":"`+victim.id+`","public_key":"k"}`), 401)
		expect(t, "token", call(t, relay, signer, "POST", "/v1/pairing/token", `{"uuid":"`+victim.id+`"}`), 401)
		expect(t, "signaling", call(t, relay, signer, "GET", "/v1/signaling?uuid="+victim.id, ""), 401)
	}
	expect(t, "unsigned revoke", revoke(t, relay, nil, victim), 401)
	expect(t, "stranger revoke", revoke(t, relay, &attacker, victim), 403)
	expect(t, "short id", call(t, relay, nil, "GET", "/v1/signaling?uuid=a", ""), 401)
	expect(t, "victim still works", turn(t, relay, &victim, victim.id), 200)
}

func TestOldSignatureIsRejected(t *testing.T) {
	relay := startRelay(t)
	d := newDevice()
	req, _ := http.NewRequest("GET", relay+"/v1/turn?uuid="+d.id, nil)
	req.Header = d.headers("GET", "/v1/turn", "", time.Now().Add(-time.Hour))
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	expect(t, "stale", resp.StatusCode, 401)
}

func TestApprovedDeviceCanRevokeOnce(t *testing.T) {
	relay := startRelay(t)
	phone, desktop, observer := newDevice(), newDevice(), newDevice()
	register(t, relay, phone, desktop)
	register(t, relay, desktop, phone)
	register(t, relay, observer)

	url := "ws" + strings.TrimPrefix(relay, "http") + "/v1/signaling?uuid=" + observer.id
	conn, _, err := websocket.DefaultDialer.Dial(url, observer.headers("GET", "/v1/signaling", "", time.Now()))
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()

	expect(t, "revoke", revoke(t, relay, &desktop, phone), 200)
	expect(t, "revoke again", revoke(t, relay, &desktop, phone), 200)
	// 403 is what makes a client lock itself.
	expect(t, "revoked turn", turn(t, relay, &phone, phone.id), 403)
	expect(t, "revoked revoking back", revoke(t, relay, &phone, desktop), 403)

	conn.SetReadDeadline(time.Now().Add(time.Second))
	notices := 0
	for {
		if _, _, err := conn.ReadMessage(); err != nil {
			break
		}
		notices++
	}
	expect(t, "broadcasts", notices, 1)
}

func TestNoTurnSecretNoCredentials(t *testing.T) {
	relay := startRelay(t)
	t.Setenv("TURN_SECRET", "")
	d := newDevice()
	expect(t, "turn", turn(t, relay, &d, d.id), 503)
}

func TestUploadsMustComeFromTheDeviceTheyName(t *testing.T) {
	relay := startRelay(t)
	d, other := newDevice(), newDevice()

	uploads := map[string]string{
		"/v1/feedback":  `{"device_uuid":"` + d.id + `","content":"hi","logs":""}`,
		"/v1/telemetry": `{"device_uuid":"` + d.id + `","payload":"{}"}`,
	}
	for path, body := range uploads {
		expect(t, path+" unsigned", call(t, relay, nil, "POST", path, body), 401)
		expect(t, path+" as another device", call(t, relay, &other, "POST", path, body), 401)
		expect(t, path+" signed", call(t, relay, &d, "POST", path, body), 200)
	}

	expect(t, "revoke", revoke(t, relay, &d, d), 200)
	for path, body := range uploads {
		expect(t, path+" after revocation", call(t, relay, &d, "POST", path, body), 403)
	}

	large := `{"device_uuid":"` + other.id + `","payload":"` + strings.Repeat("x", 5000) + `"}`
	expect(t, "oversized telemetry", call(t, relay, &other, "POST", "/v1/telemetry", large), 413)
}

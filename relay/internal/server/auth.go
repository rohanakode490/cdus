package server

import (
	"bytes"
	"crypto/ed25519"
	"encoding/base64"
	"io"
	"math/big"
	"net/http"
	"strconv"
	"strings"
	"time"
)

const (
	// shortcut: a signed request can be replayed inside this window (TLS hides it
	// in transit); add a nonce cache if the relay is ever served without TLS.
	maxClockSkew = 5 * time.Minute
	maxBodySize  = 64 << 10
	alphabet     = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"
)

// deviceKey extracts the Ed25519 public key that a libp2p PeerId is made of:
// base58 of 00 24 08 01 12 20 followed by the 32 key bytes.
func deviceKey(id string) (ed25519.PublicKey, bool) {
	if len(id) != 52 || id[0] != '1' {
		return nil, false
	}
	n := new(big.Int)
	for _, c := range id[1:] {
		i := strings.IndexRune(alphabet, c)
		if i < 0 {
			return nil, false
		}
		n.Mul(n, big.NewInt(58)).Add(n, big.NewInt(int64(i)))
	}
	raw := n.Bytes()
	if len(raw) != 37 || !bytes.Equal(raw[:5], []byte{0x24, 0x08, 0x01, 0x12, 0x20}) {
		return nil, false
	}
	return ed25519.PublicKey(raw[5:]), true
}

// signed only calls next when the request is signed by the device it names.
// Failures are 401: clients treat 403 as "you are revoked" and lock themselves.
func signed(next func(http.ResponseWriter, *http.Request, string)) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		var body []byte
		var err error
		if r.Body != nil {
			body, err = io.ReadAll(http.MaxBytesReader(w, r.Body, maxBodySize))
		}
		if err != nil {
			http.Error(w, "request too large", http.StatusRequestEntityTooLarge)
			return
		}
		r.Body = io.NopCloser(bytes.NewReader(body))

		device := r.Header.Get("X-CDUS-Device")
		ts := r.Header.Get("X-CDUS-Time")
		sig, sigErr := base64.StdEncoding.DecodeString(r.Header.Get("X-CDUS-Signature"))
		seconds, tsErr := strconv.ParseInt(ts, 10, 64)
		key, ok := deviceKey(device)
		message := r.Method + "\n" + r.URL.Path + "\n" + ts + "\n" + string(body)

		if !ok || sigErr != nil || tsErr != nil ||
			time.Since(time.Unix(seconds, 0)).Abs() > maxClockSkew ||
			!ed25519.Verify(key, []byte(message), sig) {
			http.Error(w, "unauthorized", http.StatusUnauthorized)
			return
		}
		next(w, r, device)
	}
}

// authorize rejects a request that acts for another device (401) or comes from
// a revoked one (403).
func (s *Server) authorize(w http.ResponseWriter, r *http.Request, signer, actingFor string) bool {
	if signer != actingFor {
		http.Error(w, "unauthorized", http.StatusUnauthorized)
		return false
	}
	revoked, err := s.store.IsDeviceRevoked(r.Context(), signer)
	if err != nil {
		http.Error(w, "internal error", http.StatusInternalServerError)
		return false
	}
	if revoked {
		http.Error(w, "revoked", http.StatusForbidden)
		return false
	}
	return true
}

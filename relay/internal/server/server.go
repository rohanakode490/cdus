package server

import (
	"context"
	"crypto/hmac"
	"crypto/sha1"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"log/slog"
	"net/http"
	"os"
	"runtime"
	"sync"
	"time"

	"cdus-relay/internal/domain"
	"cdus-relay/internal/hub"
	"cdus-relay/internal/store"

	"github.com/google/uuid"
)

type TokenManager struct {
	mu     sync.RWMutex
	tokens map[string]domain.Token
}

func NewTokenManager() *TokenManager {
	return &TokenManager{
		tokens: make(map[string]domain.Token),
	}
}

func (tm *TokenManager) Create(deviceUUID string) string {
	id := uuid.New().String()[:8] // Short 8-char token
	tm.mu.Lock()
	defer tm.mu.Unlock()
	tm.tokens[id] = domain.Token{
		ID:         id,
		DeviceUUID: deviceUUID,
		ExpiresAt:  time.Now().Add(60 * time.Second),
	}
	return id
}

func (tm *TokenManager) Get(id string) (string, bool) {
	tm.mu.RLock()
	defer tm.mu.RUnlock()
	t, ok := tm.tokens[id]
	if !ok || time.Now().After(t.ExpiresAt) {
		return "", false
	}
	return t.DeviceUUID, true
}

// Cleanup removes expired tokens.
func (tm *TokenManager) Cleanup() {
	tm.mu.Lock()
	defer tm.mu.Unlock()
	now := time.Now()
	for id, t := range tm.tokens {
		if now.After(t.ExpiresAt) {
			delete(tm.tokens, id)
		}
	}
}

type Server struct {
	store  store.Store
	tokens *TokenManager
	hub    *hub.Hub
	logger *slog.Logger
}

func NewServer(store store.Store, hub *hub.Hub, logger *slog.Logger) *Server {
	return &Server{
		store:  store,
		tokens: NewTokenManager(),
		hub:    hub,
		logger: logger,
	}
}

func (s *Server) Routes() http.Handler {
	mux := http.NewServeMux()
	mux.Handle("/", http.FileServer(http.Dir("static")))
	mux.HandleFunc("GET /healthz", s.handleHealthz)
	mux.HandleFunc("POST /v1/register", signed(s.handleRegister))
	mux.HandleFunc("POST /v1/revoke", signed(s.handleRevoke))
	mux.HandleFunc("POST /v1/pairing/token", signed(s.handleCreateToken))
	mux.HandleFunc("GET /v1/signaling", signed(s.handleSignaling))
	mux.HandleFunc("GET /v1/turn", signed(s.handleGetTurnCredentials))
	mux.HandleFunc("GET /stats", s.handleStats)
	mux.HandleFunc("POST /v1/feedback", signed(s.handleFeedback))
	mux.HandleFunc("POST /v1/telemetry", signed(s.handleTelemetry))
	return mux
}

func (s *Server) handleStats(w http.ResponseWriter, r *http.Request) {
	stats := s.hub.GetStats()

	// Add store stats
	deviceCount, err := s.store.CountDevices(r.Context())
	if err == nil {
		stats["total_registered_devices"] = deviceCount
	}

	// Add runtime stats
	var m runtime.MemStats
	runtime.ReadMemStats(&m)
	stats["memory_usage_mb"] = float64(m.Alloc) / 1024 / 1024

	w.Header().Set("Content-Type", "application/json")
	json.NewEncoder(w).Encode(stats)
}

func (s *Server) handleRevoke(w http.ResponseWriter, r *http.Request, signer string) {
	var req struct {
		UUID string `json:"uuid"`
	}
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		http.Error(w, "invalid request", http.StatusBadRequest)
		return
	}

	if req.UUID == "" {
		http.Error(w, "missing uuid", http.StatusBadRequest)
		return
	}

	if !s.authorize(w, r, signer, signer) {
		return
	}
	allowed := signer == req.UUID
	if !allowed {
		var err error
		if allowed, err = s.store.CanRevoke(r.Context(), req.UUID, signer); err != nil {
			s.logger.Error("failed to check approval", "error", err, "uuid", req.UUID)
			http.Error(w, "internal error", http.StatusInternalServerError)
			return
		}
	}
	if !allowed {
		http.Error(w, "not approved by that device", http.StatusForbidden)
		return
	}

	// Clients answer a notice by revoking again, so only announce it once.
	if done, err := s.store.IsDeviceRevoked(r.Context(), req.UUID); err == nil && done {
		w.WriteHeader(http.StatusOK)
		return
	}

	if err := s.store.RevokeDevice(r.Context(), req.UUID); err != nil {
		s.logger.Error("failed to revoke device", "error", err, "uuid", req.UUID)
		http.Error(w, "internal error", http.StatusInternalServerError)
		return
	}

	// Broadcast to all clients and kick the revoked one
	s.hub.BroadcastRevocation(req.UUID)
	s.hub.DisconnectClient(req.UUID)

	w.WriteHeader(http.StatusOK)
}

func (s *Server) handleHealthz(w http.ResponseWriter, r *http.Request) {
	ctx, cancel := context.WithTimeout(r.Context(), 2*time.Second)
	defer cancel()

	if err := s.store.Ping(ctx); err != nil {
		s.logger.Error("health check failed", "error", err)
		w.WriteHeader(http.StatusServiceUnavailable)
		json.NewEncoder(w).Encode(map[string]string{"status": "unhealthy", "error": err.Error()})
		return
	}

	w.WriteHeader(http.StatusOK)
	json.NewEncoder(w).Encode(map[string]string{"status": "healthy"})
}

func (s *Server) RunBackgroundTasks(ctx context.Context) {
	ticker := time.NewTicker(1 * time.Minute)
	defer ticker.Stop()

	for {
		select {
		case <-ticker.C:
			s.tokens.Cleanup()
		case <-ctx.Done():
			return
		}
	}
}

type registerRequest struct {
	UUID      string `json:"uuid"`
	PublicKey string `json:"public_key"`
	// Devices the sender paired with, which may therefore revoke it.
	Revokers []string `json:"revokers"`
}

func (s *Server) handleRegister(w http.ResponseWriter, r *http.Request, signer string) {
	var req registerRequest
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		http.Error(w, "invalid request", http.StatusBadRequest)
		return
	}

	if req.UUID == "" || req.PublicKey == "" {
		http.Error(w, "missing uuid or public_key", http.StatusBadRequest)
		return
	}
	if !s.authorize(w, r, signer, req.UUID) {
		return
	}

	device := &domain.Device{
		UUID:      req.UUID,
		PublicKey: req.PublicKey,
		CreatedAt: time.Now(),
	}

	if err := s.store.RegisterDevice(r.Context(), device); err != nil {
		s.logger.Error("failed to register device", "error", err, "uuid", req.UUID)
		http.Error(w, "internal error", http.StatusInternalServerError)
		return
	}

	if err := s.store.ApproveRevokers(r.Context(), req.UUID, req.Revokers); err != nil {
		s.logger.Error("failed to save approvals", "error", err, "uuid", req.UUID)
		http.Error(w, "internal error", http.StatusInternalServerError)
		return
	}

	w.WriteHeader(http.StatusCreated)
}

type tokenRequest struct {
	UUID string `json:"uuid"`
}

type tokenResponse struct {
	Token string `json:"token"`
}

func (s *Server) handleCreateToken(w http.ResponseWriter, r *http.Request, signer string) {
	var req tokenRequest
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		http.Error(w, "invalid request", http.StatusBadRequest)
		return
	}

	if !s.authorize(w, r, signer, req.UUID) {
		return
	}

	token := s.tokens.Create(req.UUID)
	json.NewEncoder(w).Encode(tokenResponse{Token: token})
}

func (s *Server) handleSignaling(w http.ResponseWriter, r *http.Request, signer string) {
	deviceUUID := r.URL.Query().Get("uuid")
	if deviceUUID == "" {
		http.Error(w, "missing uuid", http.StatusBadRequest)
		return
	}

	if !s.authorize(w, r, signer, deviceUUID) {
		return
	}

	s.hub.ServeWs(w, r, deviceUUID)
}

type turnResponse struct {
	Username string   `json:"username"`
	Password string   `json:"password"`
	URLs     []string `json:"urls"`
}

func (s *Server) handleGetTurnCredentials(w http.ResponseWriter, r *http.Request, signer string) {
	deviceUUID := r.URL.Query().Get("uuid")
	if deviceUUID == "" {
		http.Error(w, "missing uuid", http.StatusBadRequest)
		return
	}

	if !s.authorize(w, r, signer, deviceUUID) {
		return
	}

	// Coturn REST API authentication
	// Username: <timestamp>:<username>
	// Password: hmac-sha1(secret, username)

	secret := os.Getenv("TURN_SECRET")
	if secret == "" {
		s.logger.Warn("TURN_SECRET is not set, so TURN is disabled")
		http.Error(w, "TURN not configured", http.StatusServiceUnavailable)
		return
	}
	turnURL := os.Getenv("TURN_URL")
	if turnURL == "" {
		turnURL = "turn:localhost:3478"
	}

	timestamp := time.Now().Add(24 * time.Hour).Unix()
	username := fmt.Sprintf("%d:%s", timestamp, deviceUUID)

	h := hmac.New(sha1.New, []byte(secret))
	h.Write([]byte(username))
	password := base64.StdEncoding.EncodeToString(h.Sum(nil))

	resp := turnResponse{
		Username: username,
		Password: password,
		URLs:     []string{turnURL},
	}

	w.Header().Set("Content-Type", "application/json")
	json.NewEncoder(w).Encode(resp)
}

type feedbackRequest struct {
	DeviceUUID string `json:"device_uuid"`
	Content    string `json:"content"`
	Logs       string `json:"logs"`
}

func (s *Server) handleFeedback(w http.ResponseWriter, r *http.Request, signer string) {
	var req feedbackRequest
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		http.Error(w, "invalid request", http.StatusBadRequest)
		return
	}

	if req.DeviceUUID == "" || req.Content == "" {
		http.Error(w, "missing device_uuid or content", http.StatusBadRequest)
		return
	}

	if !s.authorize(w, r, signer, req.DeviceUUID) {
		return
	}

	if err := s.store.SaveFeedback(r.Context(), req.DeviceUUID, req.Content, req.Logs); err != nil {
		s.logger.Error("failed to save feedback", "error", err, "device_uuid", req.DeviceUUID)
		http.Error(w, "internal error", http.StatusInternalServerError)
		return
	}

	w.WriteHeader(http.StatusOK)
}

// Telemetry is a handful of counters.
const maxTelemetrySize = 4 << 10

type telemetryRequest struct {
	DeviceUUID string `json:"device_uuid"`
	Payload    string `json:"payload"`
}

func (s *Server) handleTelemetry(w http.ResponseWriter, r *http.Request, signer string) {
	var req telemetryRequest
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		http.Error(w, "invalid request", http.StatusBadRequest)
		return
	}

	if req.DeviceUUID == "" || req.Payload == "" {
		http.Error(w, "missing device_uuid or payload", http.StatusBadRequest)
		return
	}

	if !s.authorize(w, r, signer, req.DeviceUUID) {
		return
	}
	if len(req.Payload) > maxTelemetrySize {
		http.Error(w, "payload too large", http.StatusRequestEntityTooLarge)
		return
	}

	if err := s.store.SaveTelemetry(r.Context(), req.DeviceUUID, req.Payload); err != nil {
		s.logger.Error("failed to save telemetry", "error", err, "device_uuid", req.DeviceUUID)
		http.Error(w, "internal error", http.StatusInternalServerError)
		return
	}

	w.WriteHeader(http.StatusOK)
}

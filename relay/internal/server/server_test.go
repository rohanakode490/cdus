package server

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"testing"
	"time"

	"cdus-relay/internal/domain"
	"cdus-relay/internal/hub"
)

type mockStore struct {
	devices   map[string]*domain.Device
	revoked   map[string]bool
	pingError error
	regError  error
}

func newMockStore() *mockStore {
	return &mockStore{
		devices: make(map[string]*domain.Device),
		revoked: make(map[string]bool),
	}
}

func (m *mockStore) RegisterDevice(ctx context.Context, device *domain.Device) error {
	if m.regError != nil {
		return m.regError
	}
	m.devices[device.UUID] = device
	return nil
}

func (m *mockStore) GetDevice(ctx context.Context, uuid string) (*domain.Device, error) {
	return m.devices[uuid], nil
}

func (m *mockStore) RevokeDevice(ctx context.Context, uuid string) error {
	m.revoked[uuid] = true
	return nil
}

func (m *mockStore) IsDeviceRevoked(ctx context.Context, uuid string) (bool, error) {
	return m.revoked[uuid], nil
}

func (m *mockStore) Ping(ctx context.Context) error {
	return m.pingError
}

func (m *mockStore) CountDevices(ctx context.Context) (int, error) {
	return len(m.devices), nil
}

func (m *mockStore) Close() error { return nil }

func (m *mockStore) SaveFeedback(ctx context.Context, deviceUUID string, content string, logs string) error {
	return nil
}

func (m *mockStore) SaveTelemetry(ctx context.Context, deviceUUID string, payload string) error {
	return nil
}

var dev, other = newDevice(), newDevice()

// signAs signs req as whichever test device owns id, defaulting to dev.
func signAs(req *http.Request, id string, body []byte) {
	signer := dev
	if id == other.id {
		signer = other
	}
	req.Header = signer.headers(req.Method, req.URL.Path, string(body), time.Now())
}

func TestHandleRegister(t *testing.T) {
	tests := []struct {
		name       string
		reqBody    interface{}
		regError   error
		expectedOk int
	}{
		{
			name: "success",
			reqBody: registerRequest{
				UUID:      dev.id,
				PublicKey: "key-1",
			},
			expectedOk: http.StatusCreated,
		},
		{
			name:       "invalid-json",
			reqBody:    "not-json",
			expectedOk: http.StatusBadRequest,
		},
		{
			name: "missing-uuid",
			reqBody: registerRequest{
				PublicKey: "key-1",
			},
			expectedOk: http.StatusBadRequest,
		},
		{
			name: "db-error",
			reqBody: registerRequest{
				UUID:      other.id,
				PublicKey: "key-2",
			},
			regError:   errors.New("db error"),
			expectedOk: http.StatusInternalServerError,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			ms := newMockStore()
			ms.regError = tt.regError
			logger := slog.New(slog.NewJSONHandler(os.Stdout, nil))
			h := hub.NewHub(ms, logger)
			srv := NewServer(ms, h, logger)

			var body []byte
			if s, ok := tt.reqBody.(string); ok {
				body = []byte(s)
			} else {
				body, _ = json.Marshal(tt.reqBody)
			}

			req, _ := http.NewRequest("POST", "/v1/register", bytes.NewBuffer(body))
			request, _ := tt.reqBody.(registerRequest)
			signAs(req, request.UUID, body)
			rr := httptest.NewRecorder()

			srv.Routes().ServeHTTP(rr, req)

			if rr.Code != tt.expectedOk {
				t.Errorf("expected status %d, got %d", tt.expectedOk, rr.Code)
			}
		})
	}
}

func TestHandleCreateToken(t *testing.T) {
	tests := []struct {
		name       string
		uuid       string
		revoked    bool
		expectedOk int
	}{
		{
			name:       "success",
			uuid:       dev.id,
			expectedOk: http.StatusOK,
		},
		{
			name:       "revoked",
			uuid:       dev.id,
			revoked:    true,
			expectedOk: http.StatusForbidden,
		},
		{
			name:       "unregistered",
			uuid:       "device-unknown",
			expectedOk: http.StatusUnauthorized,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			ms := newMockStore()
			if tt.revoked {
				ms.revoked[tt.uuid] = true
			}
			logger := slog.New(slog.NewJSONHandler(os.Stdout, nil))
			h := hub.NewHub(ms, logger)
			srv := NewServer(ms, h, logger)

			reqBody, _ := json.Marshal(tokenRequest{UUID: tt.uuid})
			req, _ := http.NewRequest("POST", "/v1/pairing/token", bytes.NewBuffer(reqBody))
			signAs(req, tt.uuid, reqBody)
			rr := httptest.NewRecorder()

			srv.Routes().ServeHTTP(rr, req)

			if rr.Code != tt.expectedOk {
				t.Errorf("expected status %d, got %d", tt.expectedOk, rr.Code)
			}
		})
	}
}

func TestHandleHealthz(t *testing.T) {
	tests := []struct {
		name       string
		pingError  error
		expectedOk int
	}{
		{
			name:       "healthy",
			expectedOk: http.StatusOK,
		},
		{
			name:       "unhealthy",
			pingError:  errors.New("db unreachable"),
			expectedOk: http.StatusServiceUnavailable,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			ms := newMockStore()
			ms.pingError = tt.pingError
			logger := slog.New(slog.NewJSONHandler(os.Stdout, nil))
			h := hub.NewHub(ms, logger)
			srv := NewServer(ms, h, logger)

			req, _ := http.NewRequest("GET", "/healthz", nil)
			rr := httptest.NewRecorder()

			srv.Routes().ServeHTTP(rr, req)

			if rr.Code != tt.expectedOk {
				t.Errorf("expected status %d, got %d", tt.expectedOk, rr.Code)
			}
		})
	}
}

func TestTokenManager_Cleanup(t *testing.T) {
	tm := NewTokenManager()

	// Create a token that expires in the past
	id := "expired-token"
	tm.mu.Lock()
	tm.tokens[id] = domain.Token{
		ID:        id,
		ExpiresAt: time.Now().Add(-1 * time.Minute),
	}
	tm.mu.Unlock()

	// Create a valid token
	validID := tm.Create(dev.id)

	tm.Cleanup()

	if _, ok := tm.Get(id); ok {
		t.Error("expired token was not cleaned up")
	}

	if _, ok := tm.Get(validID); !ok {
		t.Error("valid token was cleaned up")
	}
}

func TestHandleGetTurnCredentials(t *testing.T) {
	t.Setenv("TURN_SECRET", "test-secret")
	tests := []struct {
		name       string
		uuid       string
		revoked    bool
		expectedOk int
	}{
		{
			name:       "success",
			uuid:       dev.id,
			expectedOk: http.StatusOK,
		},
		{
			name:       "revoked",
			uuid:       dev.id,
			revoked:    true,
			expectedOk: http.StatusForbidden,
		},
		{
			name:       "missing-uuid",
			uuid:       "",
			expectedOk: http.StatusBadRequest,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			ms := newMockStore()
			if tt.revoked {
				ms.revoked[tt.uuid] = true
			}
			logger := slog.New(slog.NewJSONHandler(os.Stdout, nil))
			h := hub.NewHub(ms, logger)
			srv := NewServer(ms, h, logger)

			url := "/v1/turn"
			if tt.uuid != "" {
				url += "?uuid=" + tt.uuid
			}
			req, _ := http.NewRequest("GET", url, nil)
			signAs(req, tt.uuid, nil)
			rr := httptest.NewRecorder()

			srv.Routes().ServeHTTP(rr, req)

			if rr.Code != tt.expectedOk {
				t.Errorf("expected status %d, got %d", tt.expectedOk, rr.Code)
			}

			if rr.Code == http.StatusOK {
				var resp turnResponse
				if err := json.NewDecoder(rr.Body).Decode(&resp); err != nil {
					t.Fatalf("failed to decode response: %v", err)
				}
				if resp.Username == "" || resp.Password == "" || len(resp.URLs) == 0 {
					t.Errorf("invalid response content: %+v", resp)
				}
			}
		})
	}
}

func TestHandleRevoke(t *testing.T) {
	tests := []struct {
		name       string
		reqBody    interface{}
		expectedOk int
	}{
		{
			name: "success",
			reqBody: map[string]string{
				"uuid": dev.id,
			},
			expectedOk: http.StatusOK,
		},
		{
			name:       "invalid-json",
			reqBody:    "not-json",
			expectedOk: http.StatusBadRequest,
		},
		{
			name:       "missing-uuid",
			reqBody:    map[string]string{},
			expectedOk: http.StatusBadRequest,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			ms := newMockStore()
			logger := slog.New(slog.NewJSONHandler(os.Stdout, nil))
			h := hub.NewHub(ms, logger)
			ctx, cancel := context.WithCancel(context.Background())
			defer cancel()
			go h.Run(ctx)
			srv := NewServer(ms, h, logger)

			var body []byte
			if s, ok := tt.reqBody.(string); ok {
				body = []byte(s)
			} else {
				body, _ = json.Marshal(tt.reqBody)
			}

			req, _ := http.NewRequest("POST", "/v1/revoke", bytes.NewBuffer(body))
			signAs(req, dev.id, body)
			rr := httptest.NewRecorder()

			srv.Routes().ServeHTTP(rr, req)

			if rr.Code != tt.expectedOk {
				t.Errorf("expected status %d, got %d", tt.expectedOk, rr.Code)
			}

			if tt.name == "success" {
				revoked, _ := ms.IsDeviceRevoked(context.Background(), dev.id)
				if !revoked {
					t.Errorf("expected device to be revoked in store")
				}
			}
		})
	}
}

func TestHandleFeedback(t *testing.T) {
	ms := newMockStore()
	logger := slog.New(slog.NewJSONHandler(os.Stdout, nil))
	h := hub.NewHub(ms, logger)
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go h.Run(ctx)
	srv := NewServer(ms, h, logger)

	reqBody := feedbackRequest{
		DeviceUUID: dev.id,
		Content:    "great app!",
		Logs:       "some logs",
	}
	body, _ := json.Marshal(reqBody)

	req, _ := http.NewRequest("POST", "/v1/feedback", bytes.NewBuffer(body))
	req.Header = dev.headers("POST", "/v1/feedback", string(body), time.Now())
	rr := httptest.NewRecorder()

	srv.Routes().ServeHTTP(rr, req)

	if rr.Code != http.StatusOK {
		t.Errorf("expected status %d, got %d", http.StatusOK, rr.Code)
	}
}

func TestHandleTelemetry(t *testing.T) {
	ms := newMockStore()
	logger := slog.New(slog.NewJSONHandler(os.Stdout, nil))
	h := hub.NewHub(ms, logger)
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go h.Run(ctx)
	srv := NewServer(ms, h, logger)

	reqBody := telemetryRequest{
		DeviceUUID: dev.id,
		Payload:    `{"sync_events": 5}`,
	}
	body, _ := json.Marshal(reqBody)

	req, _ := http.NewRequest("POST", "/v1/telemetry", bytes.NewBuffer(body))
	req.Header = dev.headers("POST", "/v1/telemetry", string(body), time.Now())
	rr := httptest.NewRecorder()

	srv.Routes().ServeHTTP(rr, req)

	if rr.Code != http.StatusOK {
		t.Errorf("expected status %d, got %d", http.StatusOK, rr.Code)
	}
}

func (m *mockStore) ApproveRevokers(ctx context.Context, uuid string, revokers []string) error {
	return nil
}

func (m *mockStore) CanRevoke(ctx context.Context, target string, requester string) (bool, error) {
	return false, nil
}

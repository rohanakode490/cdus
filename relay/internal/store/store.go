package store

import (
	"cdus-relay/internal/domain"
	"context"
)

// Store defines the persistence layer for the signaling server.
type Store interface {
	// Device management
	RegisterDevice(ctx context.Context, device *domain.Device) error
	GetDevice(ctx context.Context, uuid string) (*domain.Device, error)

	// Revocation
	RevokeDevice(ctx context.Context, uuid string) error
	IsDeviceRevoked(ctx context.Context, uuid string) (bool, error)
	ApproveRevokers(ctx context.Context, uuid string, revokers []string) error
	CanRevoke(ctx context.Context, target string, requester string) (bool, error)

	// Close closes the underlying storage.
	Close() error

	// Ping checks if the storage is reachable.
	Ping(ctx context.Context) error

	// Metrics
	CountDevices(ctx context.Context) (int, error)

	// Feedback & Telemetry
	SaveFeedback(ctx context.Context, deviceUUID string, content string, logs string) error
	SaveTelemetry(ctx context.Context, deviceUUID string, payload string) error
}

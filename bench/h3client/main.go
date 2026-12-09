package main

import (
	"context"
	"crypto/tls"
	"flag"
	"fmt"
	"io"
	"net/http"
	"os"
	"sort"
	"sync"
	"sync/atomic"
	"time"

	"github.com/quic-go/quic-go/http3"
)

type results struct {
	sync.Mutex
	latencies []float64
}

func main() {
	vus := flag.Int("vus", 10, "concurrent clients")
	duration := flag.Duration("duration", 10*time.Second, "measurement duration")
	shared := flag.Bool("shared", false, "share one transport across all clients")
	flag.Parse()
	if flag.NArg() != 1 {
		fmt.Fprintln(os.Stderr, "usage: h3client [--vus N] [--duration 10s] https://host:port/health")
		os.Exit(2)
	}
	url := flag.Arg(0)
	var succeeded, failed atomic.Uint64
	var samples results
	samples.latencies = make([]float64, 0, 100000)
	var workers sync.WaitGroup
	sharedTransport := &http3.Transport{TLSClientConfig: &tls.Config{InsecureSkipVerify: true}}
	started := time.Now()
	for range *vus {
		workers.Add(1)
		go func() {
			defer workers.Done()
			transport := sharedTransport
			if !*shared {
				transport = &http3.Transport{TLSClientConfig: &tls.Config{InsecureSkipVerify: true}}
				defer transport.Close()
			}
			client := &http.Client{Transport: transport, Timeout: 5 * time.Second}
			deadline := time.Now().Add(*duration)
			for time.Now().Before(deadline) {
				requestStarted := time.Now()
				request, err := http.NewRequestWithContext(context.Background(), http.MethodGet, url, nil)
				if err == nil {
					var response *http.Response
					response, err = client.Do(request)
					if err == nil {
						body, readErr := io.ReadAll(io.LimitReader(response.Body, 1024))
						closeErr := response.Body.Close()
						if response.StatusCode != http.StatusOK || string(body) != "ok" || readErr != nil || closeErr != nil {
							err = fmt.Errorf("unexpected response: status=%d body=%q read=%v close=%v", response.StatusCode, body, readErr, closeErr)
						}
					}
				}
				if err != nil {
					failed.Add(1)
					continue
				}
				succeeded.Add(1)
				samples.Lock()
				samples.latencies = append(samples.latencies, float64(time.Since(requestStarted).Microseconds())/1000)
				samples.Unlock()
			}
		}()
	}
	workers.Wait()
	if *shared {
		sharedTransport.Close()
	}
	elapsed := time.Since(started).Seconds()
	total := succeeded.Load() + failed.Load()
	samples.Lock()
	sort.Float64s(samples.latencies)
	percentile := func(q float64) float64 {
		if len(samples.latencies) == 0 {
			return 0
		}
		return samples.latencies[min(int(float64(len(samples.latencies))*q), len(samples.latencies)-1)]
	}
	avg := 0.0
	for _, value := range samples.latencies {
		avg += value
	}
	if len(samples.latencies) > 0 {
		avg /= float64(len(samples.latencies))
	}
	samples.Unlock()
	fmt.Printf("http_req_duration......: avg=%.2fms p(50)=%.2fms p(90)=%.2fms p(95)=%.2fms p(99)=%.2fms\n", avg, percentile(.5), percentile(.9), percentile(.95), percentile(.99))
	fmt.Printf("http_req_failed........: %.2f%%\n", 100*float64(failed.Load())/float64(max(total, 1)))
	fmt.Printf("http_reqs..............: %d %.2f/s\n", total, float64(total)/elapsed)
	if failed.Load() != 0 {
		os.Exit(1)
	}
}

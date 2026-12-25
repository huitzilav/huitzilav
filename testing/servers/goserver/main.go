// SPDX-License-Identifier: MPL-2.0

// A plain Go file server for run.sh. DELAY=300 or DELAY=1000-3000 holds back every answer by so many ms.
package main

import (
	"context"
	"fmt"
	"log"
	"math/rand/v2"
	"net"
	"net/http"
	"os"
	"os/signal"
	"syscall"
	"time"
)

type counted struct {
	http.ResponseWriter
	status int
	bytes  int64
}

func (c *counted) WriteHeader(s int) { c.status = s; c.ResponseWriter.WriteHeader(s) }
func (c *counted) Write(b []byte) (int, error) {
	n, err := c.ResponseWriter.Write(b)
	c.bytes += int64(n)
	return n, err
}

func main() {
	root, low, high := os.Getenv("WWW"), 0, 0
	if n, _ := fmt.Sscanf(os.Getenv("DELAY"), "%d-%d", &low, &high); n == 1 {
		high = low
	}
	handler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		c := &counted{w, 200, 0}
		time.Sleep(time.Duration(low+rand.IntN(high-low+1)) * time.Millisecond)
		defer func() {
			_, port, _ := net.SplitHostPort(r.RemoteAddr)
			fmt.Println(port, r.Proto, c.status, c.bytes, r.Header.Get("Range"))
		}()
		f, err := http.Dir(root).Open(r.URL.Path)
		if err != nil {
			http.NotFound(c, r)
			return
		}
		defer f.Close()
		if s, err := f.Stat(); err == nil {
			http.ServeContent(c, r, r.URL.Path, s.ModTime(), f)
		}
	})
	stop := make(chan os.Signal, 1)
	signal.Notify(stop, syscall.SIGHUP)
	for {
		s := &http.Server{Handler: handler, ErrorLog: log.New(os.Stderr, "", log.Lmicroseconds)}
		done := make(chan error, 1)
		if path := os.Getenv("UNIX_SOCKET"); path != "" {
			l, err := net.Listen("unix", path)
			if err != nil {
				log.Fatal(err)
			}
			go func() { done <- s.Serve(l) }()
		} else {
			s.Addr = "127.0.0.1:" + os.Getenv("PORT")
			go func() { done <- s.ListenAndServeTLS(os.Getenv("CERT")+"/chain.pem", os.Getenv("CERT")+"/leaf.key") }()
		}
		select {
		case err := <-done:
			log.Fatal(err)
		case <-stop:
			// Open answers go on, as with a restart behind systemd socket activation.
			go s.Shutdown(context.Background())
			<-done
		}
	}
}

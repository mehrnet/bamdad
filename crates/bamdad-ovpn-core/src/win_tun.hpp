// Windows tun adapter for the Bamdad OpenVPN sidecar.
//
// SPDX-License-Identifier: GPL-3.0-only
//
// OpenVPN 3's TunBuilderClient uses an Asio posix::stream_descriptor, which
// does not exist on Windows. This adapter keeps the same userspace packet
// bridge (loopback UDP to the Go netstack) but drives it through Winsock and
// the official ExternalTun extension point. In tunnel mode the OS-facing
// device is Wintun, created by the helper/tun2socks sidecar.

#pragma once

#ifdef _WIN32

#include <functional>
#include <memory>
#include <string>

#include <winsock2.h>

#include <openvpn/io/io.hpp>

#include <openvpn/common/options.hpp>
#include <openvpn/common/rc.hpp>
#include <openvpn/frame/frame.hpp>
#include <openvpn/log/sessionstats.hpp>
#include <openvpn/tun/builder/base.hpp>
#include <openvpn/tun/client/tunbase.hpp>
#include <openvpn/tun/client/tunprop.hpp>
#include <openvpn/tun/extern/config.hpp>
#include <openvpn/tun/tunio.hpp>

namespace openvpn {

// Minimal Asio stream shape expected by TunIO. The underlying socket is the
// already-connected loopback UDP packet bridge.
class UdpStream
{
  public:
    UdpStream(openvpn_io::io_context &io_context, SOCKET handle)
        : socket(io_context)
    {
        socket.assign(openvpn_io::ip::udp::v4(), handle);
    }

    std::size_t write_some(const openvpn_io::const_buffer &buffer)
    {
        return socket.send(buffer);
    }

    template <typename MutableBufferSequence, typename Handler>
    void async_read_some(const MutableBufferSequence &buffers, Handler handler)
    {
        socket.async_receive(buffers, std::move(handler));
    }

    void cancel()
    {
        openvpn_io::error_code error;
        socket.cancel(error);
    }

    void close()
    {
        openvpn_io::error_code error;
        socket.close(error);
    }

    void release()
    {
        socket.release();
    }

  private:
    openvpn_io::ip::udp::socket socket;
};

struct WinPacketFrom
{
    typedef std::unique_ptr<WinPacketFrom> SPtr;
    BufferAllocated buf;
};

class WinTunClient;

class WinTunStream final
    : public TunIO<WinTunClient *, WinPacketFrom, UdpStream>
{
  public:
    WinTunStream(WinTunClient *read_handler,
                 openvpn_io::io_context &io_context,
                 const Frame::Ptr &frame,
                 const SessionStats::Ptr &stats,
                 SOCKET handle)
        : TunIO(read_handler, frame, stats)
    {
        this->stream = new UdpStream(io_context, handle);
        this->name_ = "bamdad-udp";
    }
};

class WinTunClient final : public TunClient
{
  public:
    WinTunClient(openvpn_io::io_context &io_context,
                 TunClientParent &parent,
                 TunBuilderBase *builder,
                 std::function<SOCKET()> bridge,
                 const ExternalTun::Config &conf)
        : io_context_(io_context),
          parent_(parent),
          builder_(builder),
          bridge_(std::move(bridge)),
          frame_(conf.frame),
          stats_(conf.stats),
          tun_prop_(conf.tun_prop)
    {
        state_.reset(new TunProp::State());
    }

    void tun_start(const OptionList &opt, TransportClient &transcli, CryptoDCSettings &) override
    {
        try
        {
            // A reconnect may be reusing this object; drop the previous
            // bridge before installing the new tunnel settings.
            impl_.reset();

            if (!builder_->tun_builder_new())
                throw TunProp::tun_prop_error("tun_builder_new failed");

            parent_.tun_pre_tun_config();
            TunProp::configure_builder(builder_,
                                       state_.get(),
                                       stats_.get(),
                                       transcli.server_endpoint_addr(),
                                       tun_prop_,
                                       opt,
                                       nullptr,
                                       false);

            const int result = builder_->tun_builder_establish();
            if (result < 0)
            {
                parent_.tun_error(Error::TUN_IFACE_CREATE,
                                  "cannot establish the OpenVPN packet bridge");
                return;
            }

            impl_.reset(new WinTunStream(this, io_context_, frame_, stats_, bridge_()));
            impl_->start(8);
            parent_.tun_connected();
        }
        catch (const std::exception &error)
        {
            parent_.tun_error(Error::TUN_SETUP_FAILED, error.what());
        }
    }

    void stop() override
    {
        impl_.reset();
    }

    void set_disconnect() override
    {
        impl_.reset();
    }

    bool tun_send(BufferAllocated &buf) override
    {
        return impl_ && impl_->write(buf);
    }

    std::string tun_name() const override
    {
        return impl_ ? impl_->name() : "bamdad-udp";
    }

    std::string vpn_ip4() const override
    {
        return state_->vpn_ip4_addr.specified() ? state_->vpn_ip4_addr.to_string() : "";
    }

    std::string vpn_ip6() const override
    {
        return state_->vpn_ip6_addr.specified() ? state_->vpn_ip6_addr.to_string() : "";
    }

    std::string vpn_gw4() const override
    {
        return state_->vpn_ip4_gw.specified() ? state_->vpn_ip4_gw.to_string() : "";
    }

    std::string vpn_gw6() const override
    {
        return state_->vpn_ip6_gw.specified() ? state_->vpn_ip6_gw.to_string() : "";
    }

    int vpn_mtu() const override
    {
        return state_->mtu;
    }

    // TunIO callbacks. TunIO passes the buffer as an lvalue, so take the
    // smart pointer by reference.
    void tun_read_handler(WinPacketFrom::SPtr &packet)
    {
        parent_.tun_recv(packet->buf);
    }

    void tun_error_handler(const Error::Type type, const openvpn_io::error_code *error)
    {
        parent_.tun_error(type, error ? error->message() : "tun read error");
    }

  private:
    openvpn_io::io_context &io_context_;
    TunClientParent &parent_;
    TunBuilderBase *builder_;
    std::function<SOCKET()> bridge_;
    Frame::Ptr frame_;
    SessionStats::Ptr stats_;
    TunProp::Config tun_prop_;
    TunProp::State::Ptr state_;
    RCPtr<WinTunStream> impl_;
};

class WinTunFactory final : public TunClientFactory
{
  public:
    WinTunFactory(TunBuilderBase *builder,
                  std::function<SOCKET()> bridge,
                  const ExternalTun::Config &conf)
        : builder_(builder), bridge_(std::move(bridge)), conf_(conf)
    {
    }

    TunClient::Ptr new_tun_client_obj(openvpn_io::io_context &io_context,
                                      TunClientParent &parent,
                                      TransportClient *) override
    {
        return TunClient::Ptr(new WinTunClient(io_context, parent, builder_, bridge_, conf_));    }

    bool supports_epoch_data() override
    {
        // The desktop build patches the core for mbedTLS, which has no key
        // exporter, so data v3/epoch keys are unavailable.
        return false;
    }

  private:
    TunBuilderBase *builder_;
    std::function<SOCKET()> bridge_;
    ExternalTun::Config conf_;
};

} // namespace openvpn

#endif // _WIN32

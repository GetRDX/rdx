// Read-only Windows Defender Firewall inspection, the route this process has to an elevated
// change, and the two ways to run that change: directly when already elevated, or after the UAC
// consent prompt. Nothing here changes firewall policy by itself; the script src/firewall.rs
// builds does, and only as its plan says.
#define WIN32_LEAN_AND_MEAN
#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>
#include <iphlpapi.h>
#include <netioapi.h>
#include <netfw.h>
#include <netlistmgr.h>
#include <wbemidl.h>
#include <shellapi.h>
#include <shlobj.h>
#include <oleauto.h>
#include <wrl/client.h>
#include <cstdint>
#include <cwchar>
#include <cwctype>
#include <algorithm>
#include <string>
#include <unordered_map>
#include <vector>

using Microsoft::WRL::ComPtr;

namespace {
// Distinct rule shapes kept; keep in step with MAX_RULES in src/firewall.rs.
constexpr uint32_t kMaxRules = 128;
constexpr long kProtocolTcp = 6;
constexpr long kProtocolUdp = 17;
constexpr long kProtocolAny = 256;

// Rule::scope bits; keep in step with `firewall::scope` in src/firewall.rs, which says why each
// one keeps a rule from counting.
constexpr uint32_t kScopePackage = 1u << 0;
constexpr uint32_t kScopeOwner = 1u << 1;
constexpr uint32_t kScopeService = 1u << 2;
constexpr uint32_t kScopeAddresses = 1u << 3;
constexpr uint32_t kScopeRemotePorts = 1u << 4;
constexpr uint32_t kScopeInterfaceTypes = 1u << 5;
constexpr uint32_t kScopeAuthentication = 1u << 6;
constexpr uint32_t kScopeUnreadable = 1u << 7;

// RdxFirewallFacts::rdx_private and rdx_tailscale; keep in step with src/firewall.rs.
constexpr uint32_t kRdxAbsent = 0;
constexpr uint32_t kRdxOn = 1;
constexpr uint32_t kRdxOff = 2;
constexpr uint32_t kRdxElsewhere = 3;

constexpr uint32_t kMaxPromptBlocks = 4;
constexpr size_t kPromptIdUnits = 512;
constexpr size_t kAliasUnits = 257;

struct Rule {
    uint32_t allow;
    uint32_t profiles;
    uint32_t interface_scoped;
    uint32_t includes_tailscale;
    uint32_t scope;
    uint32_t disabled;
    uint32_t prompt;

    bool operator==(const Rule& other) const {
        return allow == other.allow && profiles == other.profiles &&
               interface_scoped == other.interface_scoped &&
               includes_tailscale == other.includes_tailscale && scope == other.scope &&
               disabled == other.disabled && prompt == other.prompt;
    }
};
}

struct RdxFirewallFacts {
    uint32_t enabled_profiles;
    uint32_t shielded_profiles;
    uint32_t tailscale_profile;
    uint32_t lan_profiles;
    uint32_t rule_count;
    uint32_t truncated;
    uint32_t rdx_private;
    uint32_t rdx_domain;
    uint32_t rdx_tailscale;
    Rule rules[kMaxRules];
};

struct RdxPortFacts {
    RdxFirewallFacts tcp;
    RdxFirewallFacts udp;
    uint32_t prompt_block_count;
    uint32_t prompt_block_overflow;
    wchar_t tailscale_alias[kAliasUnits];
    wchar_t prompt_blocks[kMaxPromptBlocks][kPromptIdUnits];
};

// Keep in step with `PortFacts` in src/firewall.rs, which asserts the same size.
static_assert(sizeof(RdxPortFacts) == 11860, "RdxPortFacts layout differs from src/firewall.rs");

// RDX's own rule names for one read (InstanceIDs); any may be null.
struct RdxRuleNames {
    const wchar_t* tcp_private;
    const wchar_t* tcp_domain;
    const wchar_t* tcp_tailscale;
    const wchar_t* udp_private;
    const wchar_t* udp_domain;
    const wchar_t* udp_tailscale;
};

namespace {
struct ComScope {
    HRESULT result;
    explicit ComScope(DWORD model) : result(CoInitializeEx(nullptr, model)) {}
    ~ComScope() {
        if (SUCCEEDED(result)) CoUninitialize();
    }
    bool ok() const { return SUCCEEDED(result) || result == RPC_E_CHANGED_MODE; }
};

struct Bstr {
    BSTR value = nullptr;
    ~Bstr() { SysFreeString(value); }
    BSTR* out() { return &value; }
};

bool equal_ci(const wchar_t* left, const wchar_t* right) {
    return _wcsicmp(left, right) == 0;
}

// Variables that hold the same value for every account. Keep in step with $MachineVariables in
// scripts/latency/windows/preflight.ps1.
constexpr const wchar_t* kMachineVariables[] = {
    L"SystemRoot",         L"windir",       L"SystemDrive",
    L"ProgramFiles",       L"ProgramFiles(x86)",       L"ProgramW6432",
    L"ProgramData",        L"ALLUSERSPROFILE",
    L"CommonProgramFiles", L"CommonProgramFiles(x86)", L"CommonProgramW6432",
};

bool machine_variable(const std::wstring& name) {
    for (const wchar_t* known : kMachineVariables) {
        if (equal_ci(name.c_str(), known)) return true;
    }
    return false;
}

// `value` (a rule's program as stored) with its %NAME% variables expanded, or false when one
// is not a defined machine-wide variable. Any other variable, such as %LOCALAPPDATA% or
// %USERPROFILE%, takes a value that depends on the account expanding it, so RDX cannot show
// that the rule names this user's program. A lone % is part of the path.
bool expanded(const wchar_t* value, std::wstring& path) {
    const std::wstring text(value);
    path.clear();
    size_t start = 0;
    for (size_t open = text.find(L'%'); open != std::wstring::npos; open = text.find(L'%', start)) {
        const size_t close = text.find(L'%', open + 1);
        if (close == std::wstring::npos) break;
        const std::wstring name = text.substr(open + 1, close - open - 1);
        if (!machine_variable(name)) return false;
        const DWORD size = GetEnvironmentVariableW(name.c_str(), nullptr, 0);
        if (!size) return false;
        std::wstring variable(size, L'\0');
        const DWORD length = GetEnvironmentVariableW(name.c_str(), variable.data(), size);
        if (!length || length >= size) return false;
        variable.resize(length);
        path += text.substr(start, open - start) + variable;
        start = close + 1;
    }
    path += text.substr(start);
    return true;
}

// `path` without an extended-length prefix: \\?\UNC\server\... becomes \\server\... and \\?\X becomes X.
// Canonical host paths carry the prefix, while rules name the plain path (New-NetFirewallRule rejects
// the prefix). `RuleProgram` in src/firewall.rs maps paths the same way.
std::wstring plain_path(const std::wstring& path) {
    if (path.compare(0, 4, L"\\\\?\\") != 0) return path;
    if (path.size() >= 8 && _wcsnicmp(path.c_str() + 4, L"UNC\\", 4) == 0) return L"\\\\" + path.substr(8);
    return path.substr(4);
}

// Whether a rule's stored program names `program` (a plain path): machine-wide environment
// variables such as %ProgramFiles% expanded and any extended-length prefix removed, compared
// ignoring case with the system's uppercase table, as file names are. A rule naming any other
// variable does not count.
bool same_program(const wchar_t* application, const std::wstring& program) {
    std::wstring path;
    if (!expanded(application, path)) return false;
    const std::wstring named = plain_path(path);
    return CompareStringOrdinal(named.c_str(), static_cast<int>(named.size()), program.c_str(),
                                static_cast<int>(program.size()), TRUE) == CSTR_EQUAL;
}

bool ports_include(const wchar_t* ports, uint16_t port) {
    if (!ports || !*ports || wcscmp(ports, L"*") == 0) return true;
    std::wstring list(ports);
    size_t start = 0;
    while (start <= list.size()) {
        size_t end = list.find(L',', start);
        if (end == std::wstring::npos) end = list.size();
        const std::wstring item = list.substr(start, end - start);
        const size_t dash = item.find(L'-');
        wchar_t* stop = nullptr;
        if (dash == std::wstring::npos) {
            const unsigned long value = wcstoul(item.c_str(), &stop, 10);
            if (stop && *stop == 0 && !item.empty() && value == port) return true;
        } else {
            const unsigned long low = wcstoul(item.substr(0, dash).c_str(), &stop, 10);
            const bool low_ok = stop && *stop == 0 && dash > 0;
            const unsigned long high = wcstoul(item.substr(dash + 1).c_str(), &stop, 10);
            if (low_ok && stop && *stop == 0 && low <= port && port <= high) return true;
        }
        start = end + 1;
    }
    return false;
}

// The Tailscale adapter: the one adapter whose description starts with "Tailscale" and that has
// an address in Tailscale's shared 100.64/10 range. None when no adapter or several match, so
// a rule is never bound to the wrong one.
bool adapter_guid(const IP_ADAPTER_ADDRESSES* entry, GUID& adapter) {
    if (!entry->AdapterName || !*entry->AdapterName) return false;
    std::wstring name;
    for (const char* c = entry->AdapterName; *c; ++c) name.push_back(static_cast<wchar_t>(static_cast<unsigned char>(*c)));
    return SUCCEEDED(CLSIDFromString(name.c_str(), &adapter));
}

bool private_ipv4(const uint8_t* bytes) {
    return bytes[0] == 10 || (bytes[0] == 172 && (bytes[1] & 0xf0) == 16) ||
           (bytes[0] == 192 && bytes[1] == 168);
}

bool eligible_lan_row(const IP_ADAPTER_ADDRESSES* entry, const MIB_IF_ROW2& row) {
    const bool ethernet = row.Type == IF_TYPE_ETHERNET_CSMACD &&
                          (row.PhysicalMediumType == NdisPhysicalMedium802_3 ||
                           row.PhysicalMediumType == NdisPhysicalMediumUnspecified);
    const bool wifi = row.Type == IF_TYPE_IEEE80211;
    return (ethernet || wifi) && entry->OperStatus == IfOperStatusUp && row.OperStatus == IfOperStatusUp &&
           row.AccessType == NET_IF_ACCESS_BROADCAST &&
           row.InterfaceAndOperStatusFlags.HardwareInterface &&
           row.InterfaceAndOperStatusFlags.ConnectorPresent &&
           entry->TunnelType == TUNNEL_TYPE_NONE && row.TunnelType == TUNNEL_TYPE_NONE;
}

void read_adapters(std::wstring& tailscale_alias, bool& has_tailscale, GUID& tailscale_guid,
                   std::vector<GUID>& lan_adapters) {
    has_tailscale = false;
    tailscale_alias.clear();
    lan_adapters.clear();
    ULONG size = 16 * 1024;
    std::vector<unsigned char> buffer;
    ULONG result = ERROR_BUFFER_OVERFLOW;
    for (int attempt = 0; attempt < 3 && result == ERROR_BUFFER_OVERFLOW; ++attempt) {
        buffer.resize(size);
        result = GetAdaptersAddresses(AF_INET, GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST |
                                                   GAA_FLAG_SKIP_DNS_SERVER, nullptr,
                                      reinterpret_cast<IP_ADAPTER_ADDRESSES*>(buffer.data()), &size);
    }
    if (result != NO_ERROR) return;
    int tailscale_found = 0;
    struct LanIpState {
        int count = 0;
        bool eligible = true;
        bool has_guid = false;
        GUID guid{};
    };
    std::unordered_map<uint32_t, LanIpState> lan_ips;
    for (auto* entry = reinterpret_cast<IP_ADAPTER_ADDRESSES*>(buffer.data()); entry; entry = entry->Next) {
        constexpr wchar_t kDescription[] = L"Tailscale";
        const bool is_tailscale =
            entry->Description && wcsncmp(entry->Description, kDescription, wcslen(kDescription)) == 0;
        bool shared = false;
        MIB_IF_ROW2 row{};
        row.InterfaceLuid = entry->Luid;
        const bool row_ok = GetIfEntry2(&row) == NO_ERROR;
        const bool nic_ok = row_ok && eligible_lan_row(entry, row);
        GUID entry_guid{};
        const bool guid_ok = adapter_guid(entry, entry_guid);
        for (auto* unicast = entry->FirstUnicastAddress; unicast; unicast = unicast->Next) {
            if (!unicast->Address.lpSockaddr ||
                unicast->Address.iSockaddrLength < static_cast<int>(sizeof(sockaddr_in))) {
                continue;
            }
            const auto* address = reinterpret_cast<const sockaddr_in*>(unicast->Address.lpSockaddr);
            if (address->sin_family != AF_INET) continue;
            const uint8_t* bytes = reinterpret_cast<const uint8_t*>(&address->sin_addr);
            if (is_tailscale && bytes[0] == 100 && (bytes[1] & 0xc0) == 0x40) shared = true;
            const bool ip_eligible = nic_ok && private_ipv4(bytes) && unicast->DadState == IpDadStatePreferred &&
                                     unicast->OnLinkPrefixLength >= 1 && unicast->OnLinkPrefixLength <= 30;
            LanIpState& state = lan_ips[address->sin_addr.s_addr];
            state.count += 1;
            state.eligible = state.eligible && ip_eligible;
            if (state.count == 1 && guid_ok) {
                state.has_guid = true;
                state.guid = entry_guid;
            }
        }
        if (is_tailscale && shared) {
            ++tailscale_found;
            if (tailscale_found == 1 && entry->FriendlyName && *entry->FriendlyName &&
                wcslen(entry->FriendlyName) < kAliasUnits && guid_ok) {
                tailscale_alias = entry->FriendlyName;
                tailscale_guid = entry_guid;
                has_tailscale = true;
            } else {
                tailscale_alias.clear();
                has_tailscale = false;
            }
        }
    }
    if (tailscale_found != 1) {
        tailscale_alias.clear();
        has_tailscale = false;
    }
    for (const auto& pair : lan_ips) {
        const LanIpState& state = pair.second;
        if (state.count != 1 || !state.eligible || !state.has_guid) continue;
        bool seen = false;
        for (const GUID& existing : lan_adapters) {
            if (IsEqualGUID(existing, state.guid)) {
                seen = true;
                break;
            }
        }
        if (!seen) lan_adapters.push_back(state.guid);
    }
}

uint32_t category_profile(NLM_NETWORK_CATEGORY category) {
    switch (category) {
        case NLM_NETWORK_CATEGORY_DOMAIN_AUTHENTICATED: return NET_FW_PROFILE2_DOMAIN;
        case NLM_NETWORK_CATEGORY_PRIVATE: return NET_FW_PROFILE2_PRIVATE;
        default: return NET_FW_PROFILE2_PUBLIC;
    }
}

std::vector<std::pair<GUID, uint32_t>> read_connection_profiles() {
    std::vector<std::pair<GUID, uint32_t>> result;
    ComPtr<INetworkListManager> manager;
    if (FAILED(CoCreateInstance(__uuidof(NetworkListManager), nullptr, CLSCTX_ALL, IID_PPV_ARGS(&manager)))) {
        return result;
    }
    ComPtr<IEnumNetworkConnections> connections;
    if (FAILED(manager->GetNetworkConnections(&connections)) || !connections) return result;
    for (;;) {
        ComPtr<INetworkConnection> connection;
        ULONG fetched = 0;
        if (connections->Next(1, &connection, &fetched) != S_OK || !fetched) return result;
        GUID id{};
        if (FAILED(connection->GetAdapterId(&id))) continue;
        ComPtr<INetwork> network;
        NLM_NETWORK_CATEGORY category{};
        if (FAILED(connection->GetNetwork(&network)) || !network || FAILED(network->GetCategory(&category))) continue;
        result.emplace_back(id, category_profile(category));
    }
}

uint32_t adapter_profile(const std::vector<std::pair<GUID, uint32_t>>& connections, const GUID& adapter) {
    for (const auto& pair : connections) {
        if (IsEqualGUID(pair.first, adapter)) return pair.second;
    }
    return 0;
}

// Policy is read from WMI (root\StandardCimv2, the NetSecurity classes behind Get-NetFirewallRule)
// rather than INetFwPolicy2: INetFwRule::get_ApplicationName returns a rule's program with
// every environment variable already expanded for the calling user, so a rule naming
// %LOCALAPPDATA% reads back as this user's path. WMI's default store (PersistentStore, the
// rules on this computer, the same set INetFwPolicy2 lists) returns the program as stored.
// A rule's conditions live in one row per filter class, joined to the rule by InstanceID.
//
// A token that is not elevated cannot enumerate four of those classes (ports, addresses,
// interfaces, interface types), so a start from a normal terminal reads less (Read::Limited):
// rules naming no program come from INetFwPolicy2, which has no program of theirs to expand
// and reads every condition for any user; of the rules naming this program, RDX's own are
// known by their name, Windows' prompt rules take their conditions from INetFwPolicy2, and any
// other keeps its conditions unread (complete_limited). A COM rule cannot be joined to its WMI
// row: its Name is the display name, never the InstanceID.

struct Variant {
    VARIANT value;
    Variant() { VariantInit(&value); }
    ~Variant() { VariantClear(&value); }
    bool null() const { return value.vt == VT_NULL || value.vt == VT_EMPTY; }
};

// Rule properties that older Windows releases do not define; there they read as null.
constexpr const wchar_t* kNewerProperties[] = {L"PackageFamilyName", L"RemoteDynamicKeywordAddresses"};

bool newer_property(const wchar_t* name) {
    for (const wchar_t* newer : kNewerProperties) {
        if (wcscmp(name, newer) == 0) return true;
    }
    return false;
}

// Reads `name` of `row`; false when it cannot be read.
bool property(IWbemClassObject* row, const wchar_t* name, Variant& out) {
    const HRESULT read = row->Get(name, 0, &out.value, nullptr, nullptr);
    return SUCCEEDED(read) || (read == WBEM_E_NOT_FOUND && newer_property(name));
}

// A string property; null reads as empty.
bool text(IWbemClassObject* row, const wchar_t* name, std::wstring& value) {
    value.clear();
    Variant read;
    if (!property(row, name, read)) return false;
    if (read.null()) return true;
    if (read.value.vt != VT_BSTR) return false;
    if (read.value.bstrVal) value = read.value.bstrVal;
    return true;
}

// A string-array property (a single string reads as one item); null reads as no items.
bool list(IWbemClassObject* row, const wchar_t* name, std::vector<std::wstring>& values) {
    values.clear();
    Variant read;
    if (!property(row, name, read)) return false;
    if (read.null()) return true;
    if (read.value.vt == VT_BSTR) {
        values.emplace_back(read.value.bstrVal ? read.value.bstrVal : L"");
        return true;
    }
    if (read.value.vt != (VT_ARRAY | VT_BSTR) || !read.value.parray) return false;
    LONG low = 0, high = -1;
    if (FAILED(SafeArrayGetLBound(read.value.parray, 1, &low)) ||
        FAILED(SafeArrayGetUBound(read.value.parray, 1, &high))) {
        return false;
    }
    for (LONG index = low; index <= high; ++index) {
        Bstr item;
        if (FAILED(SafeArrayGetElement(read.value.parray, &index, item.out()))) return false;
        values.emplace_back(item.value ? item.value : L"");
    }
    return true;
}

// An integer or boolean property; null reads as 0.
bool number(IWbemClassObject* row, const wchar_t* name, long& value) {
    value = 0;
    Variant read;
    if (!property(row, name, read)) return false;
    if (read.null()) return true;
    if (FAILED(VariantChangeType(&read.value, &read.value, 0, VT_I4))) return false;
    value = read.value.lVal;
    return true;
}

bool any_text(const std::wstring& value) {
    return value.empty() || value == L"*" || equal_ci(value.c_str(), L"Any");
}

// Whether a list condition names specific values rather than Any.
bool narrows(const std::vector<std::wstring>& values) {
    for (const std::wstring& value : values) {
        if (!any_text(value)) return true;
    }
    return false;
}

// MSFT_NetFirewallRule values.
constexpr long kWmiTrue = 1;
constexpr long kWmiInbound = 1;
constexpr long kWmiAllow = 2;
constexpr long kWmiAllowBypass = 3;
constexpr long kWmiBlock = 4;
constexpr uint32_t kAllProfiles = NET_FW_PROFILE2_DOMAIN | NET_FW_PROFILE2_PRIVATE | NET_FW_PROFILE2_PUBLIC;

// Filter classes read for a rule; a rule missing one of them is not counted.
constexpr uint32_t kFilterApplication = 1u << 0;
constexpr uint32_t kFilterPort = 1u << 1;
constexpr uint32_t kFilterAddress = 1u << 2;
constexpr uint32_t kFilterInterface = 1u << 3;
constexpr uint32_t kFilterInterfaceType = 1u << 4;
constexpr uint32_t kFilterSecurity = 1u << 5;
constexpr uint32_t kFilterService = 1u << 6;
constexpr uint32_t kAllFilters = (1u << 7) - 1;

// One inbound rule as the policy stores it.
struct StoredRule {
    bool enabled = false;
    bool allow = false;
    uint32_t profiles = 0;
    uint32_t scope = 0;
    uint32_t filters = 0;
    std::wstring program;  // as stored; empty for any program
    long protocol = kProtocolAny;
    std::wstring local_ports;  // comma-separated; empty for any port
    bool interface_scoped = false;
    bool includes_tailscale = false;
    // Scoped to the Tailscale adapter and nothing else.
    bool only_tailscale = false;
    // RDX's Tailscale rule read without its interface filter: on, binding not shown.
    bool binding_unread = false;
};

using StoredRules = std::unordered_map<std::wstring, StoredRule>;

long protocol_number(const std::wstring& name) {
    if (any_text(name)) return kProtocolAny;
    if (equal_ci(name.c_str(), L"TCP")) return kProtocolTcp;
    if (equal_ci(name.c_str(), L"UDP")) return kProtocolUdp;
    wchar_t* stop = nullptr;
    const unsigned long value = wcstoul(name.c_str(), &stop, 10);
    // Any other name (ICMPv4, ICMPv6) is a protocol that is neither TCP nor UDP.
    return stop && *stop == 0 && value <= 255 ? static_cast<long>(value) : -1;
}

std::wstring joined(const std::vector<std::wstring>& values) {
    if (!narrows(values)) return std::wstring();
    std::wstring text;
    for (const std::wstring& value : values) text += (text.empty() ? L"" : L",") + value;
    return text;
}

// How long an inspection may take to read the policy; a read normally takes about a second. A
// WMI service that stops answering then fails the read instead of holding `rdx host --daemon`
// or `rdx host allow-firewall`.
constexpr ULONGLONG kPolicyReadLimitMs = 10'000;

struct Deadline {
    ULONGLONG end = GetTickCount64() + kPolicyReadLimitMs;

    // Milliseconds left, 0 once the deadline has passed.
    long remaining() const {
        const ULONGLONG now = GetTickCount64();
        return now >= end ? 0 : static_cast<long>(end - now);
    }
};

// Runs a WQL query and calls `visit` with each row's InstanceID and row; false when the
// query fails, a row cannot be read or `deadline` passes first.
template <typename Visit>
bool each_row(IWbemServices* wmi, const wchar_t* query, const Deadline& deadline, Visit visit) {
    BSTR language = SysAllocString(L"WQL");
    BSTR statement = SysAllocString(query);
    ComPtr<IEnumWbemClassObject> rows;
    const HRESULT run = language && statement
        ? wmi->ExecQuery(language, statement, WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY, nullptr, &rows)
        : E_OUTOFMEMORY;
    SysFreeString(language);
    SysFreeString(statement);
    if (FAILED(run) || !rows) return false;
    for (;;) {
        const long wait = deadline.remaining();
        if (wait <= 0) return false;
        ComPtr<IWbemClassObject> row;
        ULONG fetched = 0;
        const HRESULT next = rows->Next(wait, 1, &row, &fetched);
        // WBEM_S_TIMEDOUT is a success code.
        if (FAILED(next) || next == WBEM_S_TIMEDOUT) return false;
        if (!fetched) return next == WBEM_S_FALSE;
        std::wstring id;
        if (!text(row.Get(), L"InstanceID", id) || !visit(id, row.Get())) return false;
    }
}

// The inbound rules, turned-off ones included, keyed by InstanceID.
bool read_rules(IWbemServices* wmi, const Deadline& deadline, StoredRules& rules) {
    return each_row(wmi, L"SELECT * FROM MSFT_NetFirewallRule WHERE Direction = 1", deadline,
                    [&](const std::wstring& id, IWbemClassObject* row) {
        long enabled = 0, direction = 0, action = 0, profiles = 0;
        std::wstring owner, package;
        std::vector<std::wstring> keywords;
        if (!number(row, L"Enabled", enabled) || !number(row, L"Direction", direction) ||
            !number(row, L"Action", action) || !number(row, L"Profiles", profiles) ||
            !text(row, L"Owner", owner) || !text(row, L"PackageFamilyName", package) ||
            !list(row, L"RemoteDynamicKeywordAddresses", keywords)) {
            return false;
        }
        if (direction != kWmiInbound) return true;
        StoredRule& rule = rules[id];
        rule.enabled = enabled == kWmiTrue;
        rule.allow = action == kWmiAllow || action == kWmiAllowBypass;
        // 0 is every profile.
        rule.profiles = profiles == 0 ? kAllProfiles : static_cast<uint32_t>(profiles) & kAllProfiles;
        // Allow-bypass admits only authenticated peers.
        if (action == kWmiAllowBypass) rule.scope |= kScopeAuthentication;
        if (action != kWmiAllow && action != kWmiAllowBypass && action != kWmiBlock) rule.scope |= kScopeUnreadable;
        if (!owner.empty()) rule.scope |= kScopeOwner;
        if (!package.empty()) rule.scope |= kScopePackage;
        if (narrows(keywords)) rule.scope |= kScopeAddresses;
        return true;
    });
}

// Reads every row of `filter` and hands the rows of known rules to `apply`.
template <typename Apply>
bool read_filter(IWbemServices* wmi, const Deadline& deadline, const wchar_t* query, uint32_t bit,
                 StoredRules& rules, Apply apply) {
    return each_row(wmi, query, deadline, [&](const std::wstring& id, IWbemClassObject* row) {
        const auto found = rules.find(id);
        if (found == rules.end()) return true;
        found->second.filters |= bit;
        if (!apply(row, found->second)) found->second.scope |= kScopeUnreadable;
        return true;
    });
}

bool read_application(IWbemClassObject* row, StoredRule& rule) {
    std::wstring package;
    if (!text(row, L"AppPath", rule.program) || !text(row, L"Package", package)) return false;
    if (!package.empty()) rule.scope |= kScopePackage;
    return true;
}

bool read_ports(IWbemClassObject* row, StoredRule& rule) {
    std::wstring protocol;
    std::vector<std::wstring> local, remote;
    if (!text(row, L"Protocol", protocol) || !list(row, L"LocalPort", local) ||
        !list(row, L"RemotePort", remote)) {
        return false;
    }
    rule.protocol = protocol_number(protocol);
    rule.local_ports = joined(local);
    if (narrows(remote)) rule.scope |= kScopeRemotePorts;
    return true;
}

bool read_addresses(IWbemClassObject* row, StoredRule& rule) {
    std::vector<std::wstring> local, remote;
    if (!list(row, L"LocalAddress", local) || !list(row, L"RemoteAddress", remote)) return false;
    if (narrows(local) || narrows(remote)) rule.scope |= kScopeAddresses;
    return true;
}

// The class stores authorized users and machines as SDDL strings under plural names
// (LocalUsers, RemoteUsers, RemoteMachines), null for Any; the singular LocalUser, RemoteUser
// and RemoteMachine are properties Get-NetFirewallSecurityFilter adds, which WMI does not know.
bool read_security(IWbemClassObject* row, StoredRule& rule) {
    long authentication = 0, encryption = 0, override_block = 0;
    std::wstring local_users, remote_users, remote_machines;
    if (!number(row, L"Authentication", authentication) || !number(row, L"Encryption", encryption) ||
        !number(row, L"OverrideBlockRules", override_block) || !text(row, L"LocalUsers", local_users) ||
        !text(row, L"RemoteUsers", remote_users) || !text(row, L"RemoteMachines", remote_machines)) {
        return false;
    }
    if (authentication || encryption || override_block || !any_text(local_users) ||
        !any_text(remote_users) || !any_text(remote_machines)) {
        rule.scope |= kScopeAuthentication;
    }
    return true;
}

bool read_service(IWbemClassObject* row, StoredRule& rule) {
    std::wstring service;
    if (!text(row, L"ServiceName", service)) return false;
    // "*" names every service, which still excludes an ordinary program.
    if (!service.empty() && !equal_ci(service.c_str(), L"Any")) rule.scope |= kScopeService;
    return true;
}

// How much of the policy a read could see.
enum class Read { Failed, Full, Limited };

// The filter classes that hold a rule's ports, addresses, interfaces and interface types. A
// token that is not elevated cannot enumerate them ("Access is denied"), although it can read
// the rules, their programs, security and service filters, and INetFwPolicy2.
bool read_conditions(IWbemServices* wmi, const Deadline& deadline, const std::wstring& alias, StoredRules& rules) {
    return read_filter(wmi, deadline, L"SELECT * FROM MSFT_NetProtocolPortFilter", kFilterPort, rules, read_ports) &&
           read_filter(wmi, deadline, L"SELECT * FROM MSFT_NetAddressFilter", kFilterAddress, rules, read_addresses) &&
           read_filter(wmi, deadline, L"SELECT * FROM MSFT_NetInterfaceFilter", kFilterInterface, rules,
                       [&](IWbemClassObject* row, StoredRule& rule) {
               std::vector<std::wstring> names;
               if (!list(row, L"InterfaceAlias", names)) return false;
               rule.interface_scoped = narrows(names);
               rule.only_tailscale = rule.interface_scoped && !alias.empty();
               for (const std::wstring& name : names) {
                   const bool tailscale = !alias.empty() && equal_ci(name.c_str(), alias.c_str());
                   if (tailscale) rule.includes_tailscale = true;
                   if (!tailscale) rule.only_tailscale = false;
               }
               return true;
           }) &&
           read_filter(wmi, deadline, L"SELECT * FROM MSFT_NetInterfaceTypeFilter", kFilterInterfaceType, rules,
                       [](IWbemClassObject* row, StoredRule& rule) {
               long types = 0;
               if (!number(row, L"InterfaceType", types)) return false;
               if (types != 0) rule.scope |= kScopeInterfaceTypes;
               return true;
           });
}

// Reads every rule and filter; Limited leaves `rules` as the readable classes alone give them.
Read read_policy(IWbemServices* wmi, const Deadline& deadline, const std::wstring& alias, StoredRules& rules) {
    if (!read_rules(wmi, deadline, rules) ||
        !read_filter(wmi, deadline, L"SELECT * FROM MSFT_NetApplicationFilter", kFilterApplication, rules,
                     read_application) ||
        !read_filter(wmi, deadline, L"SELECT * FROM MSFT_NetNetworkLayerSecurityFilter", kFilterSecurity, rules,
                     read_security) ||
        !read_filter(wmi, deadline, L"SELECT * FROM MSFT_NetServiceFilter", kFilterService, rules, read_service)) {
        return Read::Failed;
    }
    StoredRules readable = rules;
    if (read_conditions(wmi, deadline, alias, rules)) return Read::Full;
    rules = std::move(readable);
    return Read::Limited;
}

bool starts_with(const std::wstring& text, const wchar_t* prefix) {
    return text.compare(0, wcslen(prefix), prefix) == 0;
}

bool same_name(const std::wstring& id, const wchar_t* name) {
    return name && *name && equal_ci(id.c_str(), name);
}

std::wstring bstr_text(const Bstr& value) {
    return value.value ? std::wstring(value.value, SysStringLen(value.value)) : std::wstring();
}

// Adds `bit` when the text getter fails ("unreadable") or the value names something other than
// Any.
uint32_t text_scope(HRESULT read, const Bstr& value, uint32_t bit) {
    if (FAILED(read)) return kScopeUnreadable;
    return any_text(bstr_text(value)) ? 0 : bit;
}

// The conditions of a COM rule beyond program, protocol, local port and interface, as kScope*
// bits, read as read_rules and the filter readers read them from WMI.
uint32_t com_scope(INetFwRule* rule) {
    uint32_t scope = 0;
    Bstr service, local, remote, remote_ports, types;
    // "*" names every service, which still excludes an ordinary program.
    const HRESULT service_read = rule->get_ServiceName(service.out());
    if (FAILED(service_read)) scope |= kScopeUnreadable;
    else if (!bstr_text(service).empty()) scope |= kScopeService;
    scope |= text_scope(rule->get_LocalAddresses(local.out()), local, kScopeAddresses);
    scope |= text_scope(rule->get_RemoteAddresses(remote.out()), remote, kScopeAddresses);
    scope |= text_scope(rule->get_RemotePorts(remote_ports.out()), remote_ports, kScopeRemotePorts);
    const HRESULT types_read = rule->get_InterfaceTypes(types.out());
    if (FAILED(types_read)) scope |= kScopeUnreadable;
    else if (!equal_ci(bstr_text(types).c_str(), L"All")) scope |= kScopeInterfaceTypes;
    ComPtr<INetFwRule3> rule3;
    if (FAILED(rule->QueryInterface(IID_PPV_ARGS(&rule3)))) return scope | kScopeUnreadable;
    Bstr package, owner, local_users, remote_users, remote_machines;
    scope |= text_scope(rule3->get_LocalAppPackageId(package.out()), package, kScopePackage);
    scope |= text_scope(rule3->get_LocalUserOwner(owner.out()), owner, kScopeOwner);
    scope |= text_scope(rule3->get_LocalUserAuthorizedList(local_users.out()), local_users, kScopeAuthentication);
    scope |= text_scope(rule3->get_RemoteUserAuthorizedList(remote_users.out()), remote_users, kScopeAuthentication);
    scope |= text_scope(rule3->get_RemoteMachineAuthorizedList(remote_machines.out()), remote_machines,
                        kScopeAuthentication);
    long secure = 0;
    if (FAILED(rule3->get_SecureFlags(&secure))) scope |= kScopeUnreadable;
    else if (secure != 0) scope |= kScopeAuthentication;
    return scope;
}

// Fills the interface fields of `stored` from a COM rule's interface aliases; false when they
// cannot be read.
bool com_interfaces(INetFwRule* rule, const std::wstring& alias, StoredRule& stored) {
    Variant value;
    if (FAILED(rule->get_Interfaces(&value.value))) return false;
    if (value.null()) return true;
    if (value.value.vt != (VT_ARRAY | VT_VARIANT) || !value.value.parray) return false;
    LONG low = 0, high = -1;
    if (FAILED(SafeArrayGetLBound(value.value.parray, 1, &low)) ||
        FAILED(SafeArrayGetUBound(value.value.parray, 1, &high))) {
        return false;
    }
    std::vector<std::wstring> names;
    for (LONG index = low; index <= high; ++index) {
        Variant item;
        if (FAILED(SafeArrayGetElement(value.value.parray, &index, &item.value)) || item.value.vt != VT_BSTR) {
            return false;
        }
        names.emplace_back(item.value.bstrVal ? item.value.bstrVal : L"");
    }
    stored.interface_scoped = narrows(names);
    stored.only_tailscale = stored.interface_scoped && !alias.empty();
    for (const std::wstring& name : names) {
        const bool tailscale = !alias.empty() && equal_ci(name.c_str(), alias.c_str());
        if (tailscale) stored.includes_tailscale = true;
        if (!tailscale) stored.only_tailscale = false;
    }
    return true;
}

// One inbound COM rule, every condition read, its program in `stored.program` as COM gives it
// (per-user variables expanded); false when the rule could not be read (`skip` is set for an
// outbound rule).
bool com_rule(INetFwRule* rule, const std::wstring& alias, StoredRule& stored, bool& skip) {
    NET_FW_RULE_DIRECTION direction{};
    Bstr application;
    if (FAILED(rule->get_Direction(&direction)) || FAILED(rule->get_ApplicationName(application.out()))) return false;
    skip = direction != NET_FW_RULE_DIR_IN;
    if (skip) return true;
    VARIANT_BOOL enabled = VARIANT_FALSE;
    NET_FW_ACTION action{};
    long profiles = 0, protocol = 0;
    Bstr ports;
    if (FAILED(rule->get_Enabled(&enabled)) || FAILED(rule->get_Action(&action)) ||
        FAILED(rule->get_Profiles(&profiles)) || FAILED(rule->get_Protocol(&protocol)) ||
        FAILED(rule->get_LocalPorts(ports.out())) || !com_interfaces(rule, alias, stored)) {
        return false;
    }
    stored.program = bstr_text(application);
    stored.enabled = enabled == VARIANT_TRUE;
    stored.allow = action == NET_FW_ACTION_ALLOW;
    stored.profiles = static_cast<uint32_t>(profiles) & kAllProfiles;
    if (stored.profiles == 0) stored.profiles = kAllProfiles;
    stored.protocol = protocol;
    const std::wstring local_ports = bstr_text(ports);
    stored.local_ports = any_text(local_ports) ? std::wstring() : local_ports;
    stored.scope = com_scope(rule);
    stored.filters = kAllFilters;
    return true;
}

// The inbound rules INetFwPolicy2 lists: those naming no program into `unnamed`, keyed apart
// from every InstanceID, and those naming `program` into `named`; false when a rule cannot be
// read or `deadline` passes first.
bool com_rules(const Deadline& deadline, const std::wstring& program, const std::wstring& alias,
               StoredRules& unnamed, std::vector<StoredRule>& named) {
    ComPtr<INetFwPolicy2> policy;
    ComPtr<INetFwRules> list;
    ComPtr<IUnknown> unknown;
    ComPtr<IEnumVARIANT> items;
    if (FAILED(CoCreateInstance(__uuidof(NetFwPolicy2), nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&policy))) ||
        FAILED(policy->get_Rules(&list)) || FAILED(list->get__NewEnum(&unknown)) || FAILED(unknown.As(&items))) {
        return false;
    }
    for (size_t index = 0; deadline.remaining() > 0; ++index) {
        Variant item;
        ULONG fetched = 0;
        const HRESULT next = items->Next(1, &item.value, &fetched);
        if (next == S_FALSE || (SUCCEEDED(next) && !fetched)) return true;
        ComPtr<INetFwRule> rule;
        if (FAILED(next) || item.value.vt != VT_DISPATCH || !item.value.pdispVal ||
            FAILED(item.value.pdispVal->QueryInterface(IID_PPV_ARGS(&rule)))) {
            return false;
        }
        StoredRule stored;
        bool skip = false;
        if (!com_rule(rule.Get(), alias, stored, skip)) return false;
        if (skip) continue;
        if (stored.program.empty()) {
            // No InstanceID starts with a control character.
            unnamed[std::wstring(1, L'\1') + std::to_wstring(index)] = std::move(stored);
        } else if (same_program(stored.program.c_str(), program)) {
            named.push_back(std::move(stored));
        }
    }
    return false;
}

// The protocol RDX's rule or Windows' prompt rule `id` is for, from its name; 0 for any other.
long named_protocol(const std::wstring& id, const RdxRuleNames& names) {
    if (same_name(id, names.tcp_private) || same_name(id, names.tcp_domain) ||
        same_name(id, names.tcp_tailscale) || starts_with(id, L"TCP Query User{")) {
        return kProtocolTcp;
    }
    if (same_name(id, names.udp_private) || same_name(id, names.udp_domain) ||
        same_name(id, names.udp_tailscale) || starts_with(id, L"UDP Query User{")) {
        return kProtocolUdp;
    }
    return 0;
}

bool same_conditions(const StoredRule& left, const StoredRule& right) {
    return left.local_ports == right.local_ports && left.scope == right.scope &&
           left.interface_scoped == right.interface_scoped && left.includes_tailscale == right.includes_tailscale &&
           left.only_tailscale == right.only_tailscale;
}

// Gives Windows' prompt rule `rule` (its protocol already set) the conditions INetFwPolicy2
// shows for it. A COM rule cannot be joined to its WMI row, so the rules naming the program
// with the same protocol, state, action and profiles stand in for it: when they all have the
// same conditions, those are the rule's; otherwise, or when none matches, its conditions stay
// unread, so it is never listed for removal nor counted. Someone may have narrowed a prompt
// rule (ports, addresses, interfaces): read as plain, a start would list for removal a rule
// the change script refuses to remove, and ask on every start.
void prompt_conditions(StoredRule& rule, const std::vector<StoredRule>& named) {
    const StoredRule* found = nullptr;
    for (const StoredRule& candidate : named) {
        if (candidate.protocol != rule.protocol || candidate.enabled != rule.enabled ||
            candidate.allow != rule.allow || candidate.profiles != rule.profiles) {
            continue;
        }
        if (found && !same_conditions(*found, candidate)) {
            found = nullptr;
            break;
        }
        found = &candidate;
    }
    if (!found) {
        rule.scope |= kScopeUnreadable;
        return;
    }
    rule.scope |= found->scope;
    rule.local_ports = found->local_ports;
    rule.interface_scoped = found->interface_scoped;
    rule.includes_tailscale = found->includes_tailscale;
    rule.only_tailscale = found->only_tailscale;
}

// Completes a Limited read for `program` (a plain path). Rules naming no program come from
// INetFwPolicy2. Of the rules naming this program, RDX's own have a known shape: one protocol,
// any port and address, no interface (RDX writes its rules that way). Which adapter RDX's
// Tailscale rule is bound to is not shown, so that rule counts as on but never as a fact.
// Windows' prompt rules take their conditions from INetFwPolicy2 (prompt_conditions). Any
// other rule naming the program keeps its conditions unread: it never admits the host, and a
// block keeps the host from being reported admitted. Rules naming another program never apply.
bool complete_limited(const Deadline& deadline, const std::wstring& program, const RdxRuleNames& names,
                      const std::wstring& alias, StoredRules& rules) {
    StoredRules unnamed;
    std::vector<StoredRule> named;
    if (!com_rules(deadline, program, alias, unnamed, named)) return false;
    for (auto entry = rules.begin(); entry != rules.end();) {
        StoredRule& rule = entry->second;
        if (rule.program.empty() || any_text(rule.program)) {
            entry = rules.erase(entry);
            continue;
        }
        if (same_program(rule.program.c_str(), program)) {
            const std::wstring& id = entry->first;
            rule.filters = kAllFilters;
            rule.local_ports.clear();
            rule.protocol = named_protocol(id, names);
            if (rule.protocol == 0) {
                rule.protocol = kProtocolAny;
                rule.scope |= kScopeUnreadable;
            } else if (starts_with(id, L"TCP Query User{") || starts_with(id, L"UDP Query User{")) {
                prompt_conditions(rule, named);
            } else {
                rule.binding_unread = same_name(id, names.tcp_tailscale) || same_name(id, names.udp_tailscale);
                rule.interface_scoped = rule.binding_unread;
            }
        }
        ++entry;
    }
    rules.merge(unnamed);
    return true;
}

// Whether this enabled inbound rule is for `wanted` (TCP or UDP) traffic to `port` of
// `program` (a plain path) or of any program. Rules for another program, protocol or port
// never apply, nor do rules whose program or ports could not be read.
bool concerns(const StoredRule& rule, const std::wstring& program, uint16_t port, long wanted) {
    if (!(rule.filters & kFilterApplication) || !(rule.filters & kFilterPort)) return false;
    if (rule.protocol != wanted && rule.protocol != kProtocolAny) return false;
    if (!rule.program.empty() && !same_program(rule.program.c_str(), program)) return false;
    return rule.protocol != wanted || ports_include(rule.local_ports.c_str(), port);
}

ComPtr<IWbemServices> connect_policy() {
    ComPtr<IWbemLocator> locator;
    if (FAILED(CoCreateInstance(CLSID_WbemLocator, nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&locator)))) {
        return nullptr;
    }
    BSTR space = SysAllocString(L"ROOT\\StandardCimv2");
    ComPtr<IWbemServices> wmi;
    // Without the flag a connection to a service that stops answering waits forever; with it,
    // at most two minutes.
    const HRESULT connected = space ? locator->ConnectServer(space, nullptr, nullptr, nullptr, WBEM_FLAG_CONNECT_USE_MAX_WAIT,
                                                             nullptr, nullptr, &wmi)
                                    : E_OUTOFMEMORY;
    SysFreeString(space);
    // The process-wide COM security belongs to the host, so the proxy gets its own.
    if (FAILED(connected) ||
        FAILED(CoSetProxyBlanket(wmi.Get(), RPC_C_AUTHN_WINNT, RPC_C_AUTHZ_NONE, nullptr, RPC_C_AUTHN_LEVEL_CALL,
                                 RPC_C_IMP_LEVEL_IMPERSONATE, nullptr, EOAC_NONE))) {
        return nullptr;
    }
    return wmi;
}

void record(RdxFirewallFacts* facts, const Rule& rule) {
    for (uint32_t index = 0; index < facts->rule_count; ++index) {
        if (facts->rules[index] == rule) return;
    }
    if (facts->rule_count < kMaxRules) {
        facts->rules[facts->rule_count++] = rule;
    } else {
        facts->truncated = 1;
    }
}

// Whether Windows added this rule from its own prompt ("Windows Defender Firewall has blocked
// some features of this app") for `program`: its InstanceID is the protocol, "Query User", a
// GUID and the program path, and it names that exact program.
bool prompt_rule(const std::wstring& id, const StoredRule& rule, const std::wstring& program) {
    return (starts_with(id, L"TCP Query User{") || starts_with(id, L"UDP Query User{")) &&
           !rule.program.empty() && !any_text(rule.program) && same_program(rule.program.c_str(), program);
}

// Copies `value` into `out` (NUL-terminated, `units` including the NUL); false if it does not fit.
bool copy_text(const std::wstring& value, wchar_t* out, size_t units) {
    if (value.size() >= units) return false;
    std::copy(value.begin(), value.end(), out);
    out[value.size()] = 0;
    return true;
}
}

// Whether a rule's LocalPorts text admits `port`; exported for the Rust tests.
extern "C" int rdx_firewall_ports_include(const wchar_t* ports, uint16_t port) {
    return ports_include(ports, port) ? 1 : 0;
}

// Whether a rule whose application is `application` names the host at `program`, as
// rdx_firewall_inspect judges it; exported for the Rust tests.
extern "C" int rdx_firewall_same_program(const wchar_t* application, const wchar_t* program) {
    return application && program && same_program(application, plain_path(program)) ? 1 : 0;
}

namespace {
// Fills the profile state of `facts`; false when the policy cannot be read.
bool read_profiles(RdxFirewallFacts* facts, std::wstring& alias) {
    ComPtr<INetFwPolicy2> policy;
    if (FAILED(CoCreateInstance(__uuidof(NetFwPolicy2), nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&policy)))) return false;
    for (NET_FW_PROFILE_TYPE2 profile : {NET_FW_PROFILE2_DOMAIN, NET_FW_PROFILE2_PRIVATE, NET_FW_PROFILE2_PUBLIC}) {
        VARIANT_BOOL enabled = VARIANT_TRUE;
        VARIANT_BOOL shielded = VARIANT_TRUE;
        if (FAILED(policy->get_FirewallEnabled(profile, &enabled)) ||
            FAILED(policy->get_BlockAllInboundTraffic(profile, &shielded))) {
            return false;
        }
        if (enabled == VARIANT_TRUE) facts->enabled_profiles |= profile;
        if (shielded == VARIANT_TRUE) facts->shielded_profiles |= profile;
    }
    bool has_tailscale = false;
    GUID tailscale_guid{};
    std::vector<GUID> lan_adapters;
    read_adapters(alias, has_tailscale, tailscale_guid, lan_adapters);
    if (has_tailscale || !lan_adapters.empty()) {
        const auto connections = read_connection_profiles();
        if (has_tailscale) facts->tailscale_profile = adapter_profile(connections, tailscale_guid);
        for (const GUID& lan : lan_adapters) {
            for (const auto& pair : connections) {
                if (IsEqualGUID(pair.first, lan)) facts->lan_profiles |= pair.second;
            }
        }
    }
    return true;
}
}

namespace {
// Records the state of RDX's own rule `id` in `facts`; false when the rule may not become a
// fact (a Tailscale rule bound elsewhere never counts).
bool own_rule(const std::wstring& id, const StoredRule& rule, const wchar_t* private_name,
              const wchar_t* domain_name, const wchar_t* tailscale_name, RdxFirewallFacts* facts) {
    if (same_name(id, private_name)) {
        facts->rdx_private = rule.enabled ? kRdxOn : kRdxOff;
        return true;
    }
    if (same_name(id, domain_name)) {
        facts->rdx_domain = rule.enabled ? kRdxOn : kRdxOff;
        return true;
    }
    if (same_name(id, tailscale_name)) {
        const bool bound = rule.only_tailscale || rule.binding_unread;
        facts->rdx_tailscale = !rule.enabled ? kRdxOff : bound ? kRdxOn : kRdxElsewhere;
        return facts->rdx_tailscale != kRdxElsewhere && !rule.binding_unread;
    }
    return true;
}

void list_prompt_block(RdxPortFacts* facts, const std::wstring& id) {
    if (facts->prompt_block_count >= kMaxPromptBlocks ||
        !copy_text(id, facts->prompt_blocks[facts->prompt_block_count], kPromptIdUnits)) {
        facts->prompt_block_overflow = 1;
        return;
    }
    ++facts->prompt_block_count;
}
}

// Returns 1 with `facts` filled for `port` of `program`, 0 when the firewall policy cannot be
// read. One read serves both protocols, as reading the policy takes about a second. `names`
// (may be null) are RDX's own rules, whose states are reported outside the shape list so a
// truncated read never hides them.
extern "C" int rdx_firewall_inspect(const wchar_t* program, uint16_t port, const RdxRuleNames* names,
                                    RdxPortFacts* facts) {
    if (!program || !facts) return 0;
    const Deadline deadline;
    *facts = RdxPortFacts{};
    const RdxRuleNames none{};
    if (!names) names = &none;
    ComScope com(COINIT_MULTITHREADED);
    std::wstring alias;
    if (!com.ok() || !read_profiles(&facts->tcp, alias)) return 0;
    facts->udp = facts->tcp;
    copy_text(alias, facts->tailscale_alias, kAliasUnits);
    const ComPtr<IWbemServices> wmi = connect_policy();
    StoredRules rules;
    const Read read = wmi ? read_policy(wmi.Get(), deadline, alias, rules) : Read::Failed;
    const std::wstring host_program = plain_path(program);
    if (read == Read::Failed ||
        (read == Read::Limited && !complete_limited(deadline, host_program, *names, alias, rules))) {
        return 0;
    }
    for (const auto& [id, rule] : rules) {
        const uint32_t scope = rule.scope | (rule.filters == kAllFilters ? 0 : kScopeUnreadable);
        // A prompt block someone narrowed afterwards (a local port, address, interface or
        // interface type) is no longer Windows' pending block, and the change script never
        // removes it: it counts as an ordinary block rule.
        const bool plain = scope == 0 && rule.local_ports.empty() && !rule.interface_scoped;
        const bool prompt = prompt_rule(id, rule, host_program) && (rule.allow || plain);
        // A turned-off rule is a fact only when Windows added it from its prompt: Windows' own
        // turned-off built-in rules never count.
        if (!rule.enabled && !prompt) {
            own_rule(id, rule, names->tcp_private, names->tcp_domain, names->tcp_tailscale, &facts->tcp);
            own_rule(id, rule, names->udp_private, names->udp_domain, names->udp_tailscale, &facts->udp);
            continue;
        }
        const Rule fact{rule.allow ? 1u : 0u, rule.profiles, rule.interface_scoped ? 1u : 0u,
                        rule.includes_tailscale ? 1u : 0u, scope, rule.enabled ? 0u : 1u, prompt ? 1u : 0u};
        const bool tcp = concerns(rule, host_program, port, kProtocolTcp);
        const bool udp = concerns(rule, host_program, port, kProtocolUdp);
        if (own_rule(id, rule, names->tcp_private, names->tcp_domain, names->tcp_tailscale, &facts->tcp) && tcp) {
            record(&facts->tcp, fact);
        }
        if (own_rule(id, rule, names->udp_private, names->udp_domain, names->udp_tailscale, &facts->udp) && udp) {
            record(&facts->udp, fact);
        }
        if (prompt && rule.enabled && !rule.allow && rule.profiles == NET_FW_PROFILE2_PRIVATE && (tcp || udp)) {
            list_prompt_block(facts, id);
        }
    }
    return 1;
}

// How this process can run an elevated change: 0 already elevated, 1 through the UAC consent
// prompt, 2 not at all (session 0 has no desktop to show the prompt on).
extern "C" int rdx_firewall_route() {
    HANDLE token = nullptr;
    TOKEN_ELEVATION elevation{};
    DWORD size = 0;
    const bool elevated = OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &token) &&
                          GetTokenInformation(token, TokenElevation, &elevation, sizeof(elevation), &size) &&
                          elevation.TokenIsElevated;
    if (token) CloseHandle(token);
    if (elevated) return 0;
    DWORD session = 0;
    if (!ProcessIdToSessionId(GetCurrentProcessId(), &session) || session == 0) return 2;
    return 1;
}

namespace {
bool valid_encoded(const wchar_t* encoded) {
    if (!encoded || !*encoded) return false;
    for (const wchar_t* c = encoded; *c; ++c) {
        if (!iswalnum(*c) && *c != L'+' && *c != L'/' && *c != L'=') return false;
    }
    return true;
}

// The System32 directory, without a trailing backslash.
bool system_directory(std::wstring& path) {
    wchar_t buffer[MAX_PATH]{};
    const UINT length = GetSystemDirectoryW(buffer, MAX_PATH);
    if (!length || length >= MAX_PATH) return false;
    path.assign(buffer, length);
    return true;
}

std::wstring powershell_path(const std::wstring& system) {
    return system + L"\\WindowsPowerShell\\v1.0\\powershell.exe";
}

std::wstring powershell_arguments(const wchar_t* encoded) {
    return L"-NoProfile -NonInteractive -NoLogo -ExecutionPolicy Bypass -EncodedCommand " + std::wstring(encoded);
}

// Waits for a started PowerShell: 0 with `exit_code` set, 2 on timeout, 4 when it started but
// how it ended cannot be read (it may have run to its end).
int wait_for(HANDLE process, uint32_t timeout_ms, uint32_t* exit_code) {
    const DWORD waited = WaitForSingleObject(process, timeout_ms);
    DWORD code = 0;
    const bool finished = waited == WAIT_OBJECT_0 && GetExitCodeProcess(process, &code);
    CloseHandle(process);
    if (!finished) return waited == WAIT_TIMEOUT ? 2 : 4;
    *exit_code = code;
    return 0;
}

void add_variable(std::vector<std::pair<std::wstring, std::wstring>>& variables, const wchar_t* name,
                  const std::wstring& value) {
    if (!value.empty()) variables.emplace_back(name, value);
}

void add_folder(std::vector<std::pair<std::wstring, std::wstring>>& variables, const wchar_t* name,
                REFKNOWNFOLDERID folder) {
    PWSTR path = nullptr;
    if (SUCCEEDED(SHGetKnownFolderPath(folder, KF_FLAG_DONT_VERIFY, nullptr, &path)) && path) {
        add_variable(variables, name, path);
    }
    CoTaskMemFree(path);
}

// The environment of a directly started elevated PowerShell, built from Windows APIs rather
// than inherited, so that no CLR or .NET variable (COR_*, COMPlus_*, DOTNET_*), lockdown
// override or module path of the caller reaches it. Sorted, as Windows expects.
std::wstring built_environment(const std::wstring& system) {
    std::vector<std::pair<std::wstring, std::wstring>> variables;
    wchar_t windows[MAX_PATH]{};
    const UINT length = GetSystemWindowsDirectoryW(windows, MAX_PATH);
    if (length && length < MAX_PATH) {
        const std::wstring root(windows, length);
        add_variable(variables, L"SystemRoot", root);
        add_variable(variables, L"windir", root);
        if (root.size() >= 2 && root[1] == L':') add_variable(variables, L"SystemDrive", root.substr(0, 2));
    }
    add_variable(variables, L"ComSpec", system + L"\\cmd.exe");
    add_variable(variables, L"Path", system + L";" + system + L"\\Wbem;" + system + L"\\WindowsPowerShell\\v1.0");
    add_variable(variables, L"PATHEXT", L".COM;.EXE;.BAT;.CMD;.VBS;.VBE;.JS;.JSE;.WSF;.WSH;.MSC");
    add_variable(variables, L"PSModulePath", system + L"\\WindowsPowerShell\\v1.0\\Modules");
    wchar_t temp[MAX_PATH + 1]{};
    DWORD temp_length = GetTempPathW(MAX_PATH + 1, temp);
    if (temp_length && temp_length <= MAX_PATH) {
        std::wstring path(temp, temp_length);
        if (path.size() > 3 && path.back() == L'\\') path.pop_back();
        add_variable(variables, L"TEMP", path);
        add_variable(variables, L"TMP", path);
    }
    add_folder(variables, L"USERPROFILE", FOLDERID_Profile);
    add_folder(variables, L"APPDATA", FOLDERID_RoamingAppData);
    add_folder(variables, L"LOCALAPPDATA", FOLDERID_LocalAppData);
    add_folder(variables, L"ProgramData", FOLDERID_ProgramData);
    add_folder(variables, L"ALLUSERSPROFILE", FOLDERID_ProgramData);
    add_folder(variables, L"ProgramFiles", FOLDERID_ProgramFiles);
    add_folder(variables, L"ProgramFiles(x86)", FOLDERID_ProgramFilesX86);
    add_folder(variables, L"ProgramW6432", FOLDERID_ProgramFilesX64);
    add_folder(variables, L"CommonProgramFiles", FOLDERID_ProgramFilesCommon);
    add_folder(variables, L"CommonProgramFiles(x86)", FOLDERID_ProgramFilesCommonX86);
    add_folder(variables, L"CommonProgramW6432", FOLDERID_ProgramFilesCommonX64);
    SYSTEM_INFO info{};
    GetNativeSystemInfo(&info);
    switch (info.wProcessorArchitecture) {
        case PROCESSOR_ARCHITECTURE_AMD64: add_variable(variables, L"PROCESSOR_ARCHITECTURE", L"AMD64"); break;
        case PROCESSOR_ARCHITECTURE_ARM64: add_variable(variables, L"PROCESSOR_ARCHITECTURE", L"ARM64"); break;
        case PROCESSOR_ARCHITECTURE_INTEL: add_variable(variables, L"PROCESSOR_ARCHITECTURE", L"x86"); break;
        default: break;
    }
    add_variable(variables, L"NUMBER_OF_PROCESSORS", std::to_wstring(info.dwNumberOfProcessors));
    std::sort(variables.begin(), variables.end(), [](const auto& left, const auto& right) {
        return _wcsicmp(left.first.c_str(), right.first.c_str()) < 0;
    });
    std::wstring block;
    for (const auto& [name, value] : variables) {
        block += name + L"=" + value;
        block.push_back(L'\0');
    }
    block.push_back(L'\0');
    return block;
}
}

// Runs the system PowerShell with an encoded command directly, for a process that is already
// elevated: no prompt, no window, no inherited handles, System32 as its working directory and
// a built environment. Returns 0 with `exit_code` set, 2 on timeout, 3 when it did not start,
// 4 when it started but how it ended cannot be read.
extern "C" int rdx_run_direct_powershell(const wchar_t* encoded_command, uint32_t timeout_ms,
                                         uint32_t* exit_code) {
    std::wstring system;
    if (!exit_code || !valid_encoded(encoded_command) || !system_directory(system)) return 3;
    const std::wstring file = powershell_path(system);
    std::wstring command = L"\"" + file + L"\" " + powershell_arguments(encoded_command);
    std::wstring environment = built_environment(system);
    STARTUPINFOW startup{};
    startup.cb = sizeof(startup);
    PROCESS_INFORMATION process{};
    if (!CreateProcessW(file.c_str(), command.data(), nullptr, nullptr, FALSE,
                        CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT, environment.data(), system.c_str(),
                        &startup, &process)) {
        return 3;
    }
    CloseHandle(process.hThread);
    return wait_for(process.hProcess, timeout_ms, exit_code);
}

// Runs the system PowerShell with an encoded command after a UAC consent prompt, owned by this
// console's window so the prompt comes up in front of the terminal that asked. No limit applies
// while the prompt is up; `timeout_ms` applies once PowerShell runs.
// Returns 0 with `exit_code` set, 1 if the person declined, 2 on timeout, 3 when it did not
// start, 4 when it may have started but how it ended cannot be read.
extern "C" int rdx_run_elevated_powershell(const wchar_t* encoded_command, uint32_t timeout_ms,
                                           uint32_t* exit_code) {
    std::wstring system;
    if (!exit_code || !valid_encoded(encoded_command) || !system_directory(system)) return 3;
    const std::wstring file = powershell_path(system);
    const std::wstring parameters = powershell_arguments(encoded_command);
    ComScope com(COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
    SHELLEXECUTEINFOW info{};
    info.cbSize = sizeof(info);
    info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
    info.hwnd = GetConsoleWindow();
    info.lpVerb = L"runas";
    info.lpFile = file.c_str();
    info.lpParameters = parameters.c_str();
    info.lpDirectory = system.c_str();
    info.nShow = SW_HIDE;
    if (!ShellExecuteExW(&info)) return GetLastError() == ERROR_CANCELLED ? 1 : 3;
    if (!info.hProcess) return 4;
    return wait_for(info.hProcess, timeout_ms, exit_code);
}
